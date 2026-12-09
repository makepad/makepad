use super::*;

/// A scratch directory of its own for one test, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "agent-vm-ws-{tag}-{}-{}",
            std::process::id(),
            SANDBOX_SERIAL.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        Scratch(fs::canonicalize(dir).unwrap())
    }
    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
    fn write(&self, rel: &str, content: &str) {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.0.file_name().is_some_and(|n| n.to_string_lossy().starts_with("agent-vm-ws-")) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex(&hasher.finish())
}

#[test]
fn sha256_matches_the_standard_vectors() {
    assert_eq!(sha(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(sha(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(
        sha(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    // Fed in uneven pieces across block boundaries.
    let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    let mut hasher = Sha256::new();
    for piece in data.chunks(37) {
        hasher.update(piece);
    }
    assert_eq!(hex(&hasher.finish()), sha(&data));
    assert_eq!(sha(&[b'a'; 1_000_000]), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
}

#[test]
fn unified_diff_hunks() {
    assert_eq!(unified_diff("a\nb\n", "a\nb\n", 3), "");
    assert_eq!(unified_diff("", "x\ny\n", 3), "@@ -0,0 +1,2 @@\n+x\n+y\n");
    assert_eq!(unified_diff("x\ny\n", "", 3), "@@ -1,2 +0,0 @@\n-x\n-y\n");

    let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n";
    let new = "1\n2\nthree\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\ninserted\n20\n";
    assert_eq!(
        unified_diff(old, new, 3),
        "@@ -1,6 +1,6 @@\n 1\n 2\n-3\n+three\n 4\n 5\n 6\n@@ -17,4 +17,5 @@\n 17\n 18\n 19\n+inserted\n 20\n"
    );
    // Changes whose context touches share one hunk; one line further
    // apart they are two.
    assert_eq!(
        unified_diff("a\nb\nc\ne\n", "A\nb\nc\nE\n", 1),
        "@@ -1,4 +1,4 @@\n-a\n+A\n b\n c\n-e\n+E\n"
    );
    assert_eq!(
        unified_diff("a\nb\nc\nd\ne\n", "A\nb\nc\nd\nE\n", 1),
        "@@ -1,2 +1,2 @@\n-a\n+A\n b\n@@ -4,2 +4,2 @@\n d\n-e\n+E\n"
    );
    // More edits than the search bound: still a valid, complete diff.
    let big_old: String = (0..1500).map(|i| format!("old{i}\n")).collect();
    let big_new: String = (0..1500).map(|i| format!("new{i}\n")).collect();
    let diff = unified_diff(&big_old, &big_new, 3);
    assert!(diff.starts_with("@@ -1,1500 +1,1500 @@\n-old0\n"));
    assert_eq!(diff.lines().filter(|l| l.starts_with('+')).count(), 1500);
}

#[test]
fn workspace_roots_that_are_never_shared() {
    let scratch = Scratch::new("roots");
    scratch.write("home/someone/project/file.txt", "x");
    let home = scratch.path("home/someone");
    let ok = validate_workspace_root(&scratch.path("home/someone/project"), Some(&home)).unwrap();
    assert_eq!(ok, scratch.path("home/someone/project"));

    let refused = |path: &Path| match validate_workspace_root(path, Some(&home)) {
        Err(WorkspaceError::Refused(why)) => why,
        other => panic!("{} must be refused, got {other:?}", path.display()),
    };
    assert!(refused(Path::new("/")).contains("root"));
    assert!(refused(&home).contains("home directory"));
    assert!(refused(&scratch.path("home")).contains("contains the home directory"));
    assert!(refused(&scratch.path("home/someone/project/..")).contains("home directory"), "dots resolve first");
    assert!(refused(&scratch.path("home/someone/project/file.txt")).contains("not a directory"));
    // The first directory under the root on the way to the scratch space.
    let top_level = scratch.0.ancestors().find(|p| p.parent() == Some(Path::new("/"))).unwrap();
    assert!(refused(top_level).contains("top-level"), "{}", top_level.display());
    assert!(matches!(
        validate_workspace_root(&scratch.path("missing"), Some(&home)),
        Err(WorkspaceError::Io(_))
    ));

    // A sandbox may not live in the workspace, nor the workspace in it.
    let inside = Workspace::prepare(&scratch.path("home/someone/project"), &scratch.path("home/someone/project/sb"), WorkspaceMode::CopyOnWrite, &[]);
    assert!(matches!(inside, Err(WorkspaceError::Refused(_))), "{inside:?}");
    let around = Workspace::prepare(&scratch.path("home/someone/project"), &scratch.path("home"), WorkspaceMode::CopyOnWrite, &[]);
    assert!(matches!(around, Err(WorkspaceError::Refused(_))), "{around:?}");
}

#[test]
fn cow_sandbox_diff_apply_and_discard() {
    let scratch = Scratch::new("cow");
    scratch.write("proj/src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    scratch.write("proj/README.md", "readme\n");
    scratch.write("proj/docs/old.txt", "to delete\n");
    scratch.write("proj/keep.bin", "same\0bytes");
    scratch.write("proj/target/debug/big.o", "build output");
    #[cfg(unix)]
    std::os::unix::fs::symlink("README.md", scratch.path("proj/link")).unwrap();

    let ws = Workspace::prepare(&scratch.path("proj"), &scratch.path("sandboxes"), WorkspaceMode::CopyOnWrite, &["target"]).unwrap();
    let share = ws.share_path();
    assert!(share.starts_with(scratch.path("sandboxes")) && !ws.read_only());
    assert_eq!(fs::read_to_string(share.join("src/main.rs")).unwrap(), scratch.read("proj/src/main.rs"));
    assert!(!share.join("target").exists(), "excluded directories are not copied");
    #[cfg(unix)]
    assert_eq!(fs::read_link(share.join("link")).unwrap(), Path::new("README.md"), "links stay links");
    assert!(ws.diff().unwrap().is_empty(), "a fresh sandbox has no changes");

    // The agent works in the sandbox only.
    fs::write(share.join("src/main.rs"), "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
    fs::create_dir_all(share.join("src/new")).unwrap();
    fs::write(share.join("src/new/mod.rs"), "pub fn f() {}\n").unwrap();
    fs::write(share.join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
    fs::remove_file(share.join("docs/old.txt")).unwrap();
    fs::remove_dir(share.join("docs")).unwrap();
    fs::create_dir_all(share.join("target")).unwrap();
    fs::write(share.join("target/out.o"), "guest build output").unwrap();
    assert_eq!(scratch.read("proj/src/main.rs"), "fn main() {\n    println!(\"hi\");\n}\n", "the host is untouched");

    let diff = ws.diff().unwrap();
    let listed: Vec<(String, DiffKind)> =
        diff.entries.iter().map(|e| (e.path.to_string_lossy().into_owned(), e.kind)).collect();
    assert_eq!(
        listed,
        [
            ("blob.bin".to_string(), DiffKind::Added),
            ("docs/old.txt".to_string(), DiffKind::Deleted),
            ("src/main.rs".to_string(), DiffKind::Modified),
            ("src/new/mod.rs".to_string(), DiffKind::Added),
        ]
    );
    assert_eq!(
        (diff.count(DiffKind::Added), diff.count(DiffKind::Modified), diff.count(DiffKind::Deleted)),
        (2, 1, 1)
    );
    assert_eq!(
        diff.entries[2].preview,
        "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,3 @@\n fn main() {\n-    println!(\"hi\");\n+    println!(\"hello\");\n }\n"
    );
    assert_eq!(diff.entries[3].preview, "--- /dev/null\n+++ b/src/new/mod.rs\n@@ -0,0 +1,1 @@\n+pub fn f() {}\n");
    assert_eq!(diff.entries[1].preview, "--- a/docs/old.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-to delete\n");
    assert!(diff.entries[0].preview.contains("binary file (4 bytes)"), "{}", diff.entries[0].preview);

    // Approve everything but the binary: only that reaches the host.
    let approved: Vec<DiffEntry> = diff.entries.iter().filter(|e| e.path != Path::new("blob.bin")).cloned().collect();
    let report = ws.apply_approved_diff(&approved).unwrap();
    assert_eq!(report.skipped, []);
    assert_eq!(report.applied.len(), 3);
    assert_eq!(scratch.read("proj/src/main.rs"), "fn main() {\n    println!(\"hello\");\n}\n");
    assert_eq!(scratch.read("proj/src/new/mod.rs"), "pub fn f() {}\n");
    assert!(!scratch.path("proj/docs").exists(), "the emptied directory went with its file");
    assert!(!scratch.path("proj/blob.bin").exists(), "an unapproved entry stays in the sandbox");
    assert_eq!(scratch.read("proj/target/debug/big.o"), "build output", "excluded output is untouched");
    let left: Vec<_> = ws.diff().unwrap().entries.iter().map(|e| e.path.clone()).collect();
    assert_eq!(left, [PathBuf::from("blob.bin")]);
    let stray: Vec<_> = fs::read_dir(scratch.path("proj")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(stray.iter().all(|n| !n.to_string_lossy().contains(".tmp")), "no staging file is left: {stray:?}");

    // Discard removes the sandbox and nothing else.
    let sandbox_dir = share.parent().unwrap().to_path_buf();
    ws.discard_sandbox().unwrap();
    assert!(!sandbox_dir.exists());
    assert!(scratch.path("sandboxes").exists());
    assert_eq!(scratch.read("proj/README.md"), "readme\n");
}

#[test]
fn apply_refuses_what_the_review_did_not_see() {
    let scratch = Scratch::new("gate");
    scratch.write("proj/a.txt", "one\n");
    scratch.write("proj/b.txt", "one\n");
    scratch.write("proj/dir/c.txt", "one\n");
    scratch.write("proj/gone.txt", "bye\n");
    scratch.write("outside/secret.txt", "host secret\n");
    let ws = Workspace::prepare(&scratch.path("proj"), &scratch.path("sb"), WorkspaceMode::CopyOnWrite, &[]).unwrap();
    let share = ws.share_path();
    for name in ["a.txt", "b.txt", "dir/c.txt"] {
        fs::write(share.join(name), "two (reviewed)\n").unwrap();
    }
    fs::remove_file(share.join("gone.txt")).unwrap();
    let reviewed = ws.diff().unwrap();
    assert_eq!(reviewed.entries.len(), 4);

    // After the review: the agent swaps a.txt, the user edits b.txt on
    // the host, the agent turns `dir` into a link out of the sandbox and
    // puts gone.txt back.
    fs::write(share.join("a.txt"), "two (swapped!)\n").unwrap();
    scratch.write("proj/b.txt", "edited on the host\n");
    fs::remove_dir_all(share.join("dir")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(scratch.path("outside"), share.join("dir")).unwrap();
    fs::write(share.join("gone.txt"), "back\n").unwrap();

    let report = ws.apply_approved_diff(&reviewed.entries).unwrap();
    assert_eq!(report.applied, Vec::<PathBuf>::new());
    let why = |name: &str| {
        report.skipped.iter().find(|(p, _)| p == Path::new(name)).map(|(_, w)| w.as_str()).unwrap_or("not skipped")
    };
    assert!(why("a.txt").contains("sandbox file changed"), "{}", why("a.txt"));
    assert!(why("b.txt").contains("host file changed"), "{}", why("b.txt"));
    assert!(why("gone.txt").contains("again"), "{}", why("gone.txt"));
    #[cfg(unix)]
    assert!(why("dir/c.txt").contains("not a real directory"), "{}", why("dir/c.txt"));
    assert_eq!(scratch.read("proj/a.txt"), "one\n");
    assert_eq!(scratch.read("proj/b.txt"), "edited on the host\n");
    assert_eq!(scratch.read("proj/dir/c.txt"), "one\n");
    assert_eq!(scratch.read("proj/gone.txt"), "bye\n");

    // Entries that were never in a diff: paths that leave the workspace.
    let forged = |path: &str| DiffEntry {
        path: PathBuf::from(path),
        kind: DiffKind::Added,
        sandbox: Some([0; 32]),
        original: None,
        preview: String::new(),
    };
    let escape = scratch.path("outside/planted.txt");
    let report = ws
        .apply_approved_diff(&[forged("../outside/planted.txt"), forged(escape.to_str().unwrap()), forged("")])
        .unwrap();
    assert_eq!(report.applied, Vec::<PathBuf>::new());
    assert_eq!(report.skipped.len(), 3);
    assert!(report.skipped.iter().all(|(_, why)| why.contains("leaves the workspace") || why.contains("empty")));
    assert!(!escape.exists());
    assert_eq!(scratch.read("outside/secret.txt"), "host secret\n");

    // A host directory that is a link is never written through.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(scratch.path("outside"), scratch.path("proj/out")).unwrap();
        let mut entry = forged("out/planted.txt");
        fs::write(share.join("planted.txt"), "x").unwrap();
        entry.sandbox = Some(read_side(&share.join("planted.txt")).unwrap().digest);
        let report = ws.apply_approved_diff(&[entry]).unwrap();
        assert!(report.skipped[0].1.contains("not a real directory"), "{:?}", report.skipped);
        assert!(!escape.exists());
    }
    ws.discard_sandbox().unwrap();
}

#[test]
fn direct_modes_share_the_directory_itself() {
    let scratch = Scratch::new("direct");
    scratch.write("proj/a.txt", "one\n");
    let rw = Workspace::prepare(&scratch.path("proj"), &scratch.path("sb"), WorkspaceMode::DirectReadWrite, &[]).unwrap();
    assert_eq!(rw.share_path(), scratch.path("proj"));
    assert!(!rw.read_only());
    assert!(rw.diff().unwrap().is_empty());
    assert!(matches!(rw.apply_approved_diff(&[]), Err(WorkspaceError::Refused(_))));
    assert!(!scratch.path("sb").exists(), "no sandbox is made");
    rw.discard_sandbox().unwrap();
    assert_eq!(scratch.read("proj/a.txt"), "one\n", "discard never touches a direct workspace");

    let ro = Workspace::prepare(&scratch.path("proj"), &scratch.path("sb"), WorkspaceMode::DirectReadOnly, &[]).unwrap();
    assert!(ro.read_only());
}

#[test]
fn cow_workspace_hardened_apply_gate_git_casefold_mode_and_exec_risk() {
    use makepad_os_arm64_softvm::{dev::SetAttr, BaseMetaEntry, BaseMetaTree, CowOverlayFs, InMemoryBaseProvider, OverlayLimits};
    use makepad_os_arm64_softvm_accel::ReadOnlyVfs;

    let scratch = Scratch::new("hardening");
    scratch.write("project/normal", "before");
    let ws = Workspace::prepare(&scratch.path("project"), &scratch.path("sandboxes"), WorkspaceMode::CopyOnWrite, &[]).unwrap();
    let share = ws.share_path();
    fs::write(share.join("build.rs"), "reviewed").unwrap();
    let single = ws.diff().unwrap().entries.pop().unwrap();
    let protected = [".git/config", ".GIT/hooks/x", ".gİt/hooks/x", ".gıt/hooks/x", ".git./hooks/x", "sub/.git/",
        "sub/.ｇＩＴ/hooks/x", ".g\u{301}it/x", ".g\u{200d}it/x", ".git  /x"];
    let mut batch = Vec::new();
    for path in protected {
        batch.push(DiffEntry { path: path.into(), ..single.clone() });
    }
    for path in [
        "src/Foo.rs", "SRC/foo.rs", "άλφα", "α\u{301}λφα",
        "각", "\u{1100}\u{1161}\u{11a8}", "dir/bad\\name", "dir/bad\nname",
    ] {
        batch.push(DiffEntry { path: path.into(), ..single.clone() });
    }
    let exec: BTreeSet<_> = batch.iter().map(|e| e.path.clone()).collect();
    batch.push(single.clone());
    let refused = ws.apply_approved_diff_with_exec(&batch, &exec).unwrap();
    assert!(refused.applied.is_empty());
    assert_eq!(refused.skipped.iter().filter(|(_, s)| s.contains(".git")).count(), protected.len());
    assert_eq!(refused.skipped.iter().filter(|(_, s)| s.contains("colliding")).count(), 6);
    assert_eq!(refused.skipped.iter().filter(|(_, s)| s.contains("per-file")).count(), 1);
    assert_eq!(refused.skipped.len(), batch.len());
    for name in ["src/BUILD.RS", "src/.CARGO/config.toml", "nested/.cargo/config", "CARGO.toml", "other/AGENTS.md",
        "src/ＣＬＡＵＤＥ.MD", "app/.GITHUB/workflows/ci.yml", "x/.husky/hook", "x/.envrc", ".pre-commit-config.yaml",
        "CMakeLists.txt", "MAKEFILE", "Justfile", "Rakefile", "rust-toolchain.toml", "pkg/setup.PY.", "release.cmd",
        ".cargo", "pkg/.cargo/other", ".claude/settings.json", ".mcp.json", ".codex/config.toml", ".gemini/settings.json",
        ".cursor/rules", ".vscode/tasks.json", ".githooks/pre-commit", "package.json", "Package.swift", "pyproject.toml",
        "build.gradle", "build.gradle.kts", "flake.nix", "shell.nix", "mise.toml"] {
        assert_eq!(classify_apply_risk(Path::new(name), None), ApplyRisk::ExecutesOnHost, "{name}");
    }
    let granted = ws.apply_approved_diff_with_exec(&[single], &BTreeSet::from(["build.rs".into()])).unwrap();
    assert_eq!(granted.applied, [Path::new("build.rs")]);

    // A file deletion does not authorize removing its parent if that
    // parent existed in the guest at review, even if it disappears later.
    fs::create_dir(scratch.path("project/kept")).unwrap();
    fs::write(scratch.path("project/kept/file"), "gone").unwrap();
    fs::create_dir(share.join("kept")).unwrap();
    let deletion = ws.diff().unwrap().entries.into_iter().find(|e| e.path == Path::new("kept/file")).unwrap();
    fs::remove_dir(share.join("kept")).unwrap();
    assert_eq!(ws.apply_approved_diff(&[deletion]).unwrap().applied, [Path::new("kept/file")]);
    assert!(scratch.path("project/kept").is_dir());

    #[cfg(all(unix, not(makepad_os)))]
    {
        use std::os::unix::fs::symlink;
        let link = Path::new("disk-link");
        for target in ["normal", "build.rs"] {
            symlink(target, share.join(link)).unwrap();
            let entry = ws.diff().unwrap().entries.into_iter().find(|e| e.path == link).unwrap();
            assert!(entry.preview.contains("ExecutesOnHost"));
            let refused = ws.apply_approved_diff(std::slice::from_ref(&entry)).unwrap();
            assert!(refused.skipped[0].1.contains("per-file"));
            let granted = ws.apply_approved_diff_with_exec(&[entry], &BTreeSet::from([link.to_owned()])).unwrap();
            assert_eq!(granted.applied, [link]);
            assert_eq!(fs::read_link(scratch.path("project/disk-link")).unwrap(), Path::new(target));
            fs::remove_file(share.join(link)).unwrap();
        }
    }
    #[cfg(unix)]
    {
        gate::verify_staging_checks(&scratch.0);
        fs::rename(scratch.path("project"), scratch.path("moved-project")).unwrap();
        std::os::unix::fs::symlink(scratch.path("moved-project"), scratch.path("project")).unwrap();
        assert!(ws.apply_approved_diff(&[]).is_err(), "a substituted root must be refused");
        fs::remove_file(scratch.path("project")).unwrap();
        fs::rename(scratch.path("moved-project"), scratch.path("project")).unwrap();
    }

    let root = scratch.path("overlay");
    scratch.write("overlay/bin", "tool");
    scratch.write("overlay/stale", "old");
    scratch.write("overlay/remove/leaf", "gone");
    fs::create_dir(root.join("parent")).unwrap();
    let mut base = BaseMetaTree::default();
    base.entries.insert("existing-link".into(), BaseMetaEntry::Symlink { target: "bin".into(), mtime_s: 0, mtime_ns: 0 });
    #[cfg(all(unix, not(makepad_os)))]
    std::os::unix::fs::symlink("bin", root.join("existing-link")).unwrap();
    let parent_mode = mode_of(&fs::metadata(root.join("parent")).unwrap()).unwrap_or(0o755);
    base.entries.insert("parent".into(), BaseMetaEntry::Dir { mode: parent_mode, mtime_s: 0, mtime_ns: 0 });
    let data: Vec<_> = ["tool", "old", "gone"].iter().map(|s| s.as_bytes().to_vec()).collect();
    for (i, path) in ["bin", "stale", "remove/leaf"].iter().enumerate() {
        let mode = mode_of(&fs::metadata(root.join(path)).unwrap()).unwrap_or(0o644);
        base.entries.insert(path.to_string(), BaseMetaEntry::File { base_id: i as u32, len: data[i].len() as u64,
            mode, mtime_s: 0, mtime_ns: 0 });
    }
    let mut ov = CowOverlayFs::new(base, Box::new(InMemoryBaseProvider::new(data)), OverlayLimits::default());
    ov.unlink(1, "existing-link", 0).unwrap();
    ov.symlink(1, "existing-link", "ok", 0).unwrap();
    let bin = ov.lookup(1, "bin").unwrap().ino;
    let chmod = SetAttr { valid: 1, mode: 0o4755, ..SetAttr::default() };
    ov.setattr(bin, &chmod, 0).unwrap();
    let stale = ov.lookup(1, "stale").unwrap().ino;
    ov.write(stale, 0, b"new", 0).unwrap();
    let dir = ov.lookup(1, "remove").unwrap().ino;
    ov.unlink(dir, "leaf", 0).unwrap();
    ov.rmdir(1, "remove", 0).unwrap();
    for path in ["ok", "fOO.rs", "foo.RS", "run"] {
        let f = ov.create(1, path, if path == "run" { 0o751 } else { 0o644 }, 0, 0, 0).unwrap();
        ov.write(f.ino, 0, b"data", 0).unwrap();
    }
    ov.create(1, "bad\\name", 0o644, 0, 0, 0).unwrap();
    let git = ov.mkdir(1, ".gİt", 0o755, 0, 0).unwrap();
    ov.create(git.ino, "config", 0o644, 0, 0, 0).unwrap();
    ov.symlink(1, "a-link", "ok", 0).unwrap();
    let evil = ov.mkdir(1, "evil", 0o755, 0, 0).unwrap();
    ov.create(evil.ino, "config.toml", 0o644, 0, 0, 0).unwrap();
    ov.symlink(1, ".cargo", "evil", 0).unwrap();
    let parent = ov.lookup(1, "parent").unwrap().ino;
    ov.setattr(parent, &SetAttr { valid: 1, mode: 0o555, ..SetAttr::default() }, 0).unwrap();
    let readonly = ov.mkdir(parent, "readonly", 0o555, 0, 0).unwrap();
    ov.create(readonly.ino, "file", 0o644, 0, 0, 0).unwrap();
    ov.mkdir(1, "group-writable", 0o775, 0, 0).unwrap();
    ov.create(1, "other-writable", 0o646, 0, 0, 0).unwrap();
    ov.setattr(1, &SetAttr { valid: 1, mode: 0o750, ..SetAttr::default() }, 0).unwrap();
    let mut entries = adapt_overlay_diff(&mut ov).unwrap().entries;
    entries.reverse();
    let exec_paths = ["bin", "run", "a-link", ".cargo", "existing-link", "group-writable", "other-writable", ""];
    for e in &mut entries {
        assert!(!e.exec_approved);
        if exec_paths.contains(&e.path().to_str().unwrap()) {
            assert_eq!(e.risk, ApplyRisk::ExecutesOnHost);
            e.risk = ApplyRisk::Standard; // A caller cannot downgrade the gate.
        }
    }
    let exec_only: Vec<_> = entries.iter().filter(|e| exec_paths.contains(&e.path().to_str().unwrap())).cloned().collect();
    assert_eq!(exec_only.len(), exec_paths.len());
    let denied = apply_overlay_diff(&root, &mut ov, &exec_only).unwrap();
    assert!(denied.applied.is_empty());
    assert_eq!(denied.skipped.len(), exec_paths.len());
    assert!(denied.skipped.iter().all(|(_, why)| why.contains("per-file")));
    let mode_entry = entries.iter().find(|e| e.path() == Path::new("bin")).unwrap();
    let approved_mode = OverlayApplyEntry { exec_approved: true, ..mode_entry.clone() };
    let live = ov.diff();
    let unsupported = overlay::apply_review(&Directory::pin(&root).unwrap(), &mut ov, &[approved_mode], live, false).unwrap();
    assert_eq!(unsupported.mode_skipped, [Path::new("bin")]);
    assert!(unsupported.applied.is_empty());
    for e in &mut entries {
        e.exec_approved = matches!(e.path().to_str(), Some("bin" | "run" | "a-link" | "parent")) || e.path().starts_with(".gİt");
    }
    scratch.write("overlay/stale", "changed on host");
    #[cfg(unix)]
    let selected_root = {
        let alias = scratch.path("overlay-alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        alias
    };
    #[cfg(not(unix))]
    let selected_root = root.clone();
    let report = apply_overlay_diff(&selected_root, &mut ov, &entries).unwrap();
    assert_eq!(&report.applied[..2], [Path::new("remove/leaf"), Path::new("remove")]);
    assert!(!root.join("remove").exists());
    #[cfg(all(unix, not(makepad_os)))]
    {
        assert_eq!(report.applied.last().unwrap(), Path::new("a-link"));
        assert_eq!(fs::read_link(root.join("a-link")).unwrap(), Path::new("ok"));
        assert_eq!(mode_of(&fs::metadata(root.join("bin")).unwrap()), Some(0o755));
        assert_eq!(mode_of(&fs::metadata(root.join("run")).unwrap()), Some(0o751));
        use std::os::unix::fs::PermissionsExt;
        let parent_modes: Vec<_> = report.mode_applied.iter().filter(|p| p.starts_with("parent")).collect();
        assert_eq!(parent_modes, [Path::new("parent/readonly/file"), Path::new("parent/readonly"), Path::new("parent")]);
        for path in ["parent", "parent/readonly"] {
            assert_eq!(mode_of(&fs::metadata(root.join(path)).unwrap()), Some(0o555));
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert!(report.mode_applied.contains(&PathBuf::from("bin")));
    }
    assert_eq!(scratch.read("overlay/ok"), "data");
    assert!(root.join("parent/readonly/file").is_file());
    assert!(root.join("evil/config.toml").is_file());
    assert!(report.skipped.iter().any(|(path, why)| path == Path::new(".cargo") && why.contains("per-file")));
    assert_eq!(fs::symlink_metadata(root.join(".cargo")).unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(scratch.read("overlay/stale"), "changed on host");
    assert!(!root.join("foo.RS").exists());
    assert!(!root.join("fOO.rs").exists());
    assert!(!root.join(".gİt").exists());
    assert!(report.skipped.iter().any(|(p, why)| p == Path::new("bad\\name") && why.contains("guest path")));
    assert!(report.skipped.iter().any(|(p, why)| p == Path::new("stale") && why.contains("host file changed")));
    #[cfg(all(unix, not(makepad_os)))]
    {
        let outside = scratch.path("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("redirect")).unwrap();
        let dir = ov.mkdir(1, "redirect", 0o755, 0, 0).unwrap();
        ov.create(dir.ino, "escaped", 0o644, 0, 0, 0).unwrap();
        let only: Vec<_> = adapt_overlay_diff(&mut ov).unwrap().entries.into_iter().filter(|e| e.path().starts_with("redirect")).collect();
        let blocked = apply_overlay_diff(&root, &mut ov, &only).unwrap();
        assert_eq!(blocked.skipped.len(), 2);
        assert!(blocked.applied.is_empty());
        assert!(!outside.join("escaped").exists());
    }
}

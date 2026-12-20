//! In-memory `ReadOnlyVfs` fixtures and a session driver for the fidelity tests.
//!
//! The fixture trees mirror the trees the pinned outputs were recorded on with
//! GNU grep 3.12, GNU findutils 4.11 and ripgrep 15 on Linux. Directory sizes
//! follow btrfs (twice the summed name lengths) so `find -size` on directories
//! is deterministic; readdir is in byte order, as `CowOverlayFs` returns it.

use std::collections::BTreeMap;

use makepad_os_arm64_softvm_accel::{AccelFallback, AccelRequest, AccelSession, AccelStep, AccelTarget, AccelTool, ReadOnlyVfs, VfsDirEntry, VfsKind, VfsMeta};

pub struct Node {
    kind: VfsKind,
    parent: u64,
    children: BTreeMap<String, u64>,
    data: Vec<u8>,
}

pub struct MockVfs {
    nodes: Vec<Node>,
    /// Every trait call, so tests can prove a stalled session does no I/O.
    pub ops: u64,
    /// `readdir_after` calls alone.
    pub readdirs: u64,
    /// Short-read mode: `read_at` returns at most this many bytes (0: no limit).
    pub max_read: usize,
    /// `(ino, reads, data)`: after `reads` reads of `ino`, its contents become `data`.
    pub swap: Option<(u64, u32, Vec<u8>)>,
    swap_reads: u32,
}

pub const ROOT: u64 = 1;

impl MockVfs {
    pub fn new() -> Self {
        let root = Node { kind: VfsKind::Dir, parent: ROOT, children: BTreeMap::new(), data: Vec::new() };
        MockVfs { nodes: vec![root], ops: 0, readdirs: 0, max_read: 0, swap: None, swap_reads: 0 }
    }

    /// Points a directory's `..` elsewhere (a hostile VFS, e.g. a cycle).
    pub fn set_parent(&mut self, ino: u64, parent: u64) {
        self.nodes[(ino - 1) as usize].parent = parent;
    }

    fn node(&self, ino: u64) -> Option<&Node> {
        self.nodes.get((ino as usize).checked_sub(1)?)
    }

    /// Resolves `path` from `cwd` (absolute paths from the root).
    pub fn resolve(&self, cwd: u64, path: &str) -> u64 {
        let mut ino = if path.starts_with('/') { ROOT } else { cwd };
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => ino = self.node(ino).expect("node").parent,
                name => ino = *self.node(ino).expect("node").children.get(name).unwrap_or_else(|| panic!("no {path}")),
            }
        }
        ino
    }

    fn add(&mut self, path: &str, kind: VfsKind, data: &[u8]) -> u64 {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = if dir.is_empty() { ROOT } else { self.mkdir(dir) };
        if let Some(&ino) = self.node(parent).expect("parent").children.get(name) {
            return ino;
        }
        self.nodes.push(Node { kind, parent, children: BTreeMap::new(), data: data.to_vec() });
        let ino = self.nodes.len() as u64;
        self.nodes[(parent - 1) as usize].children.insert(name.to_string(), ino);
        ino
    }

    /// `mkdir -p` from the root.
    pub fn mkdir(&mut self, path: &str) -> u64 {
        let mut ino = ROOT;
        let mut sofar = String::new();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            sofar.push('/');
            sofar.push_str(part);
            ino = match self.node(ino).expect("dir").children.get(part) {
                Some(&child) => child,
                None => self.add(&sofar[1..], VfsKind::Dir, b""),
            };
        }
        ino
    }

    /// Adds a file; an existing path keeps its node and data.
    pub fn file(&mut self, path: &str, data: &[u8]) -> u64 {
        self.add(path, VfsKind::File, data)
    }

    /// Replaces a file's contents.
    pub fn write(&mut self, ino: u64, data: &[u8]) {
        self.nodes[(ino - 1) as usize].data = data.to_vec();
    }

    pub fn symlink(&mut self, path: &str, target: &str) -> u64 {
        self.add(path, VfsKind::Symlink, target.as_bytes())
    }
}

impl ReadOnlyVfs for MockVfs {
    fn getattr(&mut self, ino: u64) -> Result<VfsMeta, i32> {
        self.ops += 1;
        let node = self.node(ino).ok_or(-2)?;
        let size = match node.kind {
            VfsKind::Dir => node.children.keys().map(|k| 2 * k.len() as u64).sum(),
            _ => node.data.len() as u64,
        };
        Ok(VfsMeta { ino, kind: node.kind, size, mode: 0o644, mtime_ns: 0 })
    }

    fn lookup(&mut self, parent: u64, name: &str) -> Result<VfsMeta, i32> {
        self.ops += 1;
        let node = self.node(parent).ok_or(-2)?;
        if node.kind != VfsKind::Dir {
            return Err(-20);
        }
        let ino = match name {
            "." => parent,
            ".." => node.parent,
            _ => *node.children.get(name).ok_or(-2)?,
        };
        self.ops -= 1;
        self.getattr(ino)
    }

    fn readdir_after(&mut self, dir_ino: u64, after_name: Option<&str>, max_entries: usize) -> Result<Vec<VfsDirEntry>, i32> {
        self.ops += 1;
        self.readdirs += 1;
        let node = self.node(dir_ino).ok_or(-2)?;
        if node.kind != VfsKind::Dir {
            return Err(-20);
        }
        let iter = node.children.iter().filter(|(name, _)| after_name.is_none_or(|a| name.as_str() > a));
        Ok(iter.take(max_entries).map(|(name, &ino)| VfsDirEntry { ino, kind: self.node(ino).expect("child").kind, name: name.clone() }).collect())
    }

    fn read_at(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        self.ops += 1;
        if self.swap.as_ref().is_some_and(|(sino, _, _)| *sino == ino) {
            self.swap_reads += 1;
            if self.swap.as_ref().is_some_and(|(_, reads, _)| self.swap_reads > *reads) {
                let (_, _, data) = self.swap.take().expect("swap");
                self.nodes[(ino - 1) as usize].data = data;
                self.swap_reads = 0;
            }
        }
        let limit = if self.max_read == 0 { buf.len() } else { buf.len().min(self.max_read) };
        let buf = &mut buf[..limit];
        let node = self.node(ino).ok_or(-2)?;
        if node.kind != VfsKind::File {
            return Err(-21);
        }
        let start = (offset as usize).min(node.data.len());
        let n = buf.len().min(node.data.len() - start);
        buf[..n].copy_from_slice(&node.data[start..start + n]);
        Ok(n)
    }

    fn readlink(&mut self, ino: u64) -> Result<String, i32> {
        self.ops += 1;
        let node = self.node(ino).ok_or(-2)?;
        if node.kind != VfsKind::Symlink {
            return Err(-22);
        }
        Ok(String::from_utf8_lossy(&node.data).into_owned())
    }
}

/// The tree the GNU grep/find outputs were recorded on (cwd `/proj`).
pub fn gnu_tree() -> (MockVfs, u64) {
    let mut v = MockVfs::new();
    let cwd = v.mkdir("proj");
    v.mkdir("proj/.git");
    v.mkdir("proj/src/sub");
    v.mkdir("proj/empty_dir");
    v.file("proj/ctx.txt", CTX);
    v.file("proj/one.txt", b"abc\n");
    v.file("proj/empty.txt", b"");
    v.file("proj/bin.dat", b"foo\0bar\nfoo\n");
    v.file("proj/src/a.rs", b"foo rs\n");
    v.file("proj/latin1.txt", b"caf\xe9 foo\n");
    v.file("proj/utf.txt", "café foo\nnaïve\n".as_bytes());
    v.file("proj/late.txt", &late(400));
    v.file("proj/words.txt", b"foo_bar foo-bar foo\n");
    (v, cwd)
}

/// The tree of the first ripgrep recording: hidden entries, binary files.
pub fn rg_tree() -> (MockVfs, u64) {
    let mut v = MockVfs::new();
    let cwd = v.mkdir("proj");
    v.mkdir("proj/.git");
    v.mkdir("proj/src/sub");
    v.file("proj/ctx.txt", CTX);
    v.file("proj/one.txt", b"abc\n");
    v.file("proj/bin.dat", b"foo\0bar\nfoo\n");
    v.file("proj/src/.h.rs", b"foo hidden\n");
    v.file("proj/src/a.rs", b"foo rs\n");
    v.file("proj/.hid/x.txt", b"foo hid\n");
    v.file("proj/anc.txt", b"ab\nab\n");
    let mut late_small = b"foo early\n".to_vec();
    late_small.extend_from_slice(&[b'x'; 9000]);
    late_small.extend_from_slice(b"\n\0\nfoo late\n");
    v.file("proj/late.txt", &late_small);
    v.file("proj/late70.txt", &late(700));
    (v, cwd)
}

/// The tree of the second ripgrep recording: nested ignore files of every kind,
/// plus a symlink (never followed by any of the tools).
pub fn ignore_tree() -> (MockVfs, u64) {
    let mut v = MockVfs::new();
    let cwd = v.mkdir("proj");
    for d in ["proj/src/nested", "proj/gen", "proj/target/debug", "proj/build", "proj/docs", "proj/empty_dir", "proj/prec"] {
        v.mkdir(d);
    }
    v.file("proj/ctx.txt", CTX);
    v.file("proj/one.txt", b"abc\n");
    v.file("proj/empty.txt", b"");
    v.file("proj/.gitignore", b"target/\n*.log\n!keep.log\n/root.txt\nbuild/\n");
    v.file("proj/app.log", b"foo log\n");
    v.file("proj/keep.log", b"foo keep\n");
    v.file("proj/root.txt", b"foo root\n");
    v.file("proj/src/nested/root.txt", b"foo deep\n");
    v.file("proj/target/debug/out.rs", b"foo t\n");
    v.file("proj/build/gen.rs", b"foo b\n");
    v.file("proj/docs/build", b"foo docbuild\n");
    v.file("proj/prec/.gitignore", b"!x.txt\n");
    v.file("proj/prec/.ignore", b"x.txt\ny.txt\n");
    v.file("proj/prec/.rgignore", b"!y.txt\n");
    v.file("proj/prec/x.txt", b"foo x\n");
    v.file("proj/prec/y.txt", b"foo y\n");
    v.file("proj/gen/.gitignore", b"*.rs\n!important.rs\n");
    v.file("proj/gen/a.rs", b"foo a\n");
    v.file("proj/gen/important.rs", b"foo imp\n");
    v.file("proj/words.txt", b"foo_bar foo-bar foo\n");
    v.file("proj/.git/info/exclude", b"# comment\n");
    v.file("proj/.git/config", b"foo in git\n");
    v.symlink("proj/link.rs", "gen/a.rs");
    (v, cwd)
}

pub const CTX: &[u8] = b"foo1\nbar\nfoo2\nbaz\nqux\nfoo3\nx\ny\nz\nw\nfoo4\n";

/// `foo early`, `lines` 100-byte lines, a NUL line, then `foo late`.
pub fn late(lines: usize) -> Vec<u8> {
    let mut data = b"foo early\n".to_vec();
    for _ in 0..lines {
        data.extend_from_slice(&[b'x'; 99]);
        data.push(b'\n');
    }
    data.extend_from_slice(b"\0\nfoo late\n");
    data
}

pub struct Ctx {
    pub cwd: u64,
    pub locale: &'static str,
    pub stdout_is_tty: bool,
    pub stdin_is_pipe_or_file: bool,
    pub has_external_ignore_cfg: bool,
}

impl Ctx {
    pub fn new(cwd: u64) -> Self {
        Ctx { cwd, locale: "C.UTF-8", stdout_is_tty: false, stdin_is_pipe_or_file: false, has_external_ignore_cfg: false }
    }

    /// `line` is `tool args... @ paths...` for rg/grep and `tool [-P] paths... @ expr...`
    /// for find; tokens are split on spaces.
    pub fn request(&self, vfs: &MockVfs, line: &str) -> AccelRequest {
        let (head, tail) = line.split_once(" @").unwrap_or((line, ""));
        let mut head: Vec<String> = head.split(' ').filter(|t| !t.is_empty()).map(String::from).collect();
        let tail: Vec<String> = tail.split(' ').filter(|t| !t.is_empty()).map(String::from).collect();
        let tool = match head.remove(0).as_str() {
            "rg" => AccelTool::Ripgrep,
            "grep" => AccelTool::Grep,
            "find" => AccelTool::Find,
            other => panic!("unknown tool {other}"),
        };
        self.request_argv(vfs, tool, head, tail)
    }

    pub fn request_argv(&self, vfs: &MockVfs, tool: AccelTool, head: Vec<String>, tail: Vec<String>) -> AccelRequest {
        let (args, paths): (Vec<String>, Vec<String>) = if tool == AccelTool::Find {
            let paths: Vec<String> = head.iter().filter(|t| !t.starts_with('-')).cloned().collect();
            (head.into_iter().chain(tail).collect(), paths)
        } else {
            (head.into_iter().chain(tail.iter().cloned()).collect(), tail)
        };
        let targets = paths.iter().map(|p| AccelTarget { ino: vfs.resolve(self.cwd, p), display: p.clone() }).collect();
        AccelRequest {
            tool,
            cwd_ino: self.cwd,
            args,
            targets,
            stdin_is_tty: false,
            stdout_is_tty: self.stdout_is_tty,
            stdin_is_pipe_or_file: self.stdin_is_pipe_or_file,
            locale: self.locale.to_string(),
            has_external_ignore_cfg: self.has_external_ignore_cfg,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub code: Option<i32>,
    pub fallback: Option<&'static str>,
    pub need_fuel: usize,
    /// Most VFS calls one `step` made.
    pub max_ops_per_step: u64,
    /// Most stdout bytes produced but not yet returned, after any `step`.
    pub max_pending: usize,
}

/// Drives a session to its end with `fuel` per step, granting credit on demand.
pub fn drive(vfs: &mut MockVfs, req: AccelRequest, fuel: u64, credit: u32) -> Result<Outcome, AccelFallback> {
    let mut session = AccelSession::start_with_credit(req, credit)?;
    let mut out = Outcome::default();
    for _ in 0..50_000_000u64 {
        let mut f = fuel;
        let ops = vfs.ops;
        let step = session.step(vfs, &mut f);
        out.max_ops_per_step = out.max_ops_per_step.max(vfs.ops - ops);
        out.max_pending = out.max_pending.max(session.pending_stdout());
        match step {
            AccelStep::NeedMoreFuel => out.need_fuel += 1,
            AccelStep::WaitingForCredit => session.add_credit(credit.max(1)),
            AccelStep::Stdout(b) => {
                assert!(!b.is_empty() && b.len() <= 16 * 1024, "stdout chunk of {} bytes", b.len());
                out.stdout.extend_from_slice(&b);
            }
            AccelStep::Stderr(b) => out.stderr.extend_from_slice(&b),
            AccelStep::Fallback(fb) => {
                assert!(out.stdout.is_empty() && out.stderr.is_empty(), "fallback after output");
                out.fallback = Some(fb.reason);
                return Ok(out);
            }
            AccelStep::Done(code) => {
                out.code = Some(code);
                return Ok(out);
            }
        }
    }
    panic!("session did not finish");
}

/// Runs one command line with ample fuel and credit.
pub fn run(vfs: &mut MockVfs, ctx: &Ctx, line: &str) -> Outcome {
    let req = ctx.request(vfs, line);
    match drive(vfs, req, 1 << 40, 4 * 1024 * 1024) {
        Ok(out) => out,
        Err(fb) => panic!("`{line}` fell back at start: {}", fb.reason),
    }
}

/// Asserts stdout, stderr and the exit code of one command line.
pub fn check(vfs: &mut MockVfs, ctx: &Ctx, line: &str, stdout: &[u8], stderr: &[u8], code: i32) {
    let out = run(vfs, ctx, line);
    assert_eq!(out.fallback, None, "`{line}` fell back mid-run");
    assert_eq!(String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(stdout), "stdout of `{line}`");
    assert_eq!(out.stdout, stdout, "stdout bytes of `{line}`");
    assert_eq!(String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(stderr), "stderr of `{line}`");
    assert_eq!(out.code, Some(code), "exit code of `{line}`");
}

/// Asserts that a command line falls back, at start or before its first byte.
pub fn falls_back(vfs: &mut MockVfs, ctx: &Ctx, line: &str) -> &'static str {
    let req = ctx.request(vfs, line);
    match drive(vfs, req, 1 << 40, 4 * 1024 * 1024) {
        Err(fb) => fb.reason,
        Ok(Outcome { fallback: Some(reason), .. }) => reason,
        Ok(out) => panic!("`{line}` did not fall back: {out:?}"),
    }
}

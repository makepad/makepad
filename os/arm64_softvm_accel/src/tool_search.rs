//! `rg` and `grep -r` sessions: operand setup, ripgrep's parent ignore-file
//! discovery, the walk with each tool's filters, and the per-file scans.
//!
//! Every unit of work is small (one VFS call, one ignore-file line, one glob
//! DP row, one scanned line) so a session resumes at any fuel boundary with
//! byte-identical output.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::glob::{parse_ignore_line_bounded, Glob, GlobRun, GlobScratch, IgnoreBudget, IgnoreMatch, IgnoreScope, IgnoreStack, RuleScan, StackScan};
use crate::search_args::{self, OutMode, SearchConfig, TypeMatch, TypeScan};
use crate::search_core::{FileScan, ScanResult, Shared};
use crate::walk::{valid_batch, WalkEntry, WalkError, WalkStep, Walker, BATCH_SIZE};
use crate::{charge, errno_text, AccelFallback, AccelRequest, Out, ReadOnlyVfs, VfsKind, Work, ENOENT, FUEL_VFS_OP, MAX_IGNORE_FILE_BYTES, MAX_WALK_DEPTH};

/// Read size for ignore files and the explicit-file binary prescan.
const READ_CHUNK: usize = 16 * 1024;

struct Root {
    ino: u64,
    display: String,
    kind: VfsKind,
}

/// ripgrep loads the ignore files of every parent of a search root. Walks up
/// with `lookup(dir, "..")` and finds each directory's name in its parent.
struct Discover {
    /// The operand being set up.
    idx: usize,
    child: u64,
    parent: Option<u64>,
    after: Option<String>,
    /// Names from the root upward: the root's name in its parent, then the parent's, ...
    chain: Vec<String>,
    /// Ancestor scopes, nearest first (`scopes[k]` belongs to the ancestor `k + 1` levels up).
    scopes: Vec<IgnoreScope>,
    root_scope: IgnoreScope,
    /// Rules and glob tokens held by `root_scope` and `scopes` together.
    total_rules: usize,
    total_tokens: usize,
    /// Directories met so far, to catch a `..` cycle.
    seen: Vec<u64>,
}

/// One step of loading a directory's `.git` marker and ignore files.
#[derive(Clone, Copy)]
enum LoadStep {
    Git,
    GitInfo(u64),
    GitExclude(u64),
    /// Look up ignore file `which` (0 `.rgignore`, 1 `.ignore`, 2 `.gitignore`).
    Lookup(u8),
    /// Read file `which` (3: `.git/info/exclude`) from its inode.
    Read(u8, u64),
    /// Parse file `which` from a byte offset, line by line.
    Parse(u8, usize),
}

/// A resumable scope load: one VFS call, or lines while fuel lasts, per unit
/// of work. Each rule is charged to `budget` before it is kept.
struct LoadScope {
    dir: u64,
    step: LoadStep,
    scope: IgnoreScope,
    file: Vec<u8>,
    budget: IgnoreBudget,
}

/// What a finished scope load continues with.
enum Then {
    /// The root scope of operand `idx`: discover its parents next.
    Root(usize),
    /// A parent's scope during discovery.
    Ancestor(Box<Discover>),
    /// A walked directory to enter.
    Enter { idx: usize, entry: WalkEntry, display: String },
}

enum Phase {
    Stat(usize),
    Prescan { idx: usize, off: u64, head: [u8; 2] },
    Target(usize),
    Load(Box<LoadScope>, Then),
    Discover(Box<Discover>),
    Walk(usize),
    Check(Box<Check>),
    Done,
}

/// The filter checks of a walked entry, or of grep operand `idx` when `entry`
/// is `None`, resumable between any two glob DP rows.
struct Check {
    idx: usize,
    entry: Option<WalkEntry>,
    display: String,
    /// The entry's path below the topmost ignore scope (rg walks only).
    full: String,
    rules: Rules,
    whitelisted: bool,
}

/// The check under way: rg tries overrides, ignore files, then types.
enum Rules {
    Overrides(RuleScan),
    Ignores(StackScan),
    Types(TypeScan),
    /// grep `--include`/`--exclude` (files) or `--exclude-dir` (directories).
    GrepFile(ExScan),
    GrepDir(ExScan),
}

const IGNORE_NAMES: [&str; 3] = [".rgignore", ".ignore", ".gitignore"];

enum Fail {
    Fallback(&'static str),
    Vfs(i32),
}

pub(crate) struct SearchEngine {
    cfg: SearchConfig,
    roots: Vec<Root>,
    explicit: bool,
    with_filename: bool,
    phase: Phase,
    shared: Shared,
    scan: Option<FileScan>,
    walker: Walker,
    ignores: IgnoreStack,
    /// Path of the walk root relative to the topmost parent scope, with a trailing `/`.
    prefix: String,
    scratch: GlobScratch,
    listed_any: bool,
    /// Reused read buffer for ignore files and the prescan.
    chunk: Vec<u8>,
}

impl SearchEngine {
    pub fn new(req: &AccelRequest) -> Result<Self, AccelFallback> {
        let cfg = search_args::parse(req)?;
        let explicit = !req.targets.is_empty();
        let roots = if explicit {
            req.targets.iter().map(|t| Root { ino: t.ino, display: t.display.clone(), kind: VfsKind::Dir }).collect()
        } else {
            // Both tools search `.` without printing a `./` prefix (GNU grep's `omit_dot_slash`).
            alloc::vec![Root { ino: req.cwd_ino, display: String::new(), kind: VfsKind::Dir }]
        };
        Ok(SearchEngine {
            cfg,
            roots,
            explicit,
            with_filename: true,
            phase: Phase::Stat(0),
            shared: Shared::default(),
            scan: None,
            walker: Walker::new(),
            ignores: IgnoreStack::new(),
            prefix: String::new(),
            scratch: GlobScratch::new(),
            listed_any: false,
            chunk: Vec::new(),
        })
    }

    fn tool(&self) -> &'static str {
        if self.cfg.rg {
            "rg"
        } else {
            "grep"
        }
    }

    fn cap(&self, reason: &'static str, path: &str, what: &str) -> Work {
        let mut message = Vec::new();
        message.extend_from_slice(self.tool().as_bytes());
        message.extend_from_slice(b": ");
        if !path.is_empty() {
            message.extend_from_slice(path.as_bytes());
            message.extend_from_slice(b": ");
        }
        message.extend_from_slice(what.as_bytes());
        message.push(b'\n');
        Work::Cap { reason, message, code: 2 }
    }

    fn fail(&self, fail: Fail, path: &str) -> Work {
        match fail {
            Fail::Fallback(reason) => self.cap(reason, path, reason),
            Fail::Vfs(e) => self.cap("VFS error during the walk", path, errno_text(e)),
        }
    }

    pub fn work(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, out: &mut Out) -> Work {
        if let Some(scan) = self.scan.as_mut() {
            return match scan.work(vfs, fuel, &self.cfg, &mut self.shared, out) {
                ScanResult::Continue => Work::Continue,
                ScanResult::FileDone => {
                    self.scan = None;
                    Work::Continue
                }
                ScanResult::Quit => Work::Finished(0),
                ScanResult::Cap { reason, message } => Work::Cap { reason, message, code: 2 },
            };
        }
        match core::mem::replace(&mut self.phase, Phase::Done) {
            Phase::Stat(i) => self.stat(vfs, fuel, i),
            Phase::Prescan { idx, off, head } => self.prescan(vfs, fuel, idx, off, head),
            Phase::Target(idx) => self.target(fuel, idx, out),
            Phase::Load(mut ls, then) => match self.load_step(vfs, fuel, &mut ls) {
                Ok(false) => {
                    self.phase = Phase::Load(ls, then);
                    Work::Continue
                }
                Ok(true) => self.loaded(core::mem::take(&mut ls.scope), then),
                Err(f) => {
                    let display = match &then {
                        Then::Root(idx) => self.display_of(*idx),
                        Then::Ancestor(d) => self.display_of(d.idx),
                        Then::Enter { display, .. } => display.clone(),
                    };
                    self.fail(f, &display)
                }
            },
            Phase::Discover(d) => self.discover(vfs, fuel, d),
            Phase::Walk(idx) => self.walk(vfs, fuel, idx, out),
            Phase::Check(c) => self.run_check(fuel, c, out),
            Phase::Done => {
                let found = if self.cfg.mode == OutMode::ListFiles { self.listed_any } else { self.shared.selected_any };
                Work::Finished(if found { 0 } else { 1 })
            }
        }
    }

    fn display_of(&self, idx: usize) -> String {
        self.roots.get(idx).map(|r| r.display.clone()).unwrap_or_default()
    }

    /// Stats operand `i`, one per unit of work.
    fn stat(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, i: usize) -> Work {
        if let Some(root) = self.roots.get(i) {
            charge(fuel, FUEL_VFS_OP);
            let kind = match vfs.getattr(root.ino) {
                Ok(meta) => meta.kind,
                Err(e) => return self.cap("VFS error on an operand", &root.display, errno_text(e)),
            };
            if kind == VfsKind::Symlink {
                return self.cap("symlink operand", &root.display, "symlink operand");
            }
            if let Some(root) = self.roots.get_mut(i) {
                root.kind = kind;
            }
            self.phase = Phase::Stat(i + 1);
            return Work::Continue;
        }
        let single_file = self.explicit && self.roots.len() == 1 && self.roots.first().is_some_and(|r| r.kind == VfsKind::File);
        self.with_filename = self.cfg.with_filename.unwrap_or(!single_file);
        self.phase = if self.cfg.rg && self.cfg.mode != OutMode::ListFiles { Phase::Prescan { idx: 0, off: 0, head: [0; 2] } } else { Phase::Target(0) };
        Work::Continue
    }

    /// ripgrep searches an explicit file in its binary "convert" mode (and with
    /// a memory map on Linux), which the accelerator does not reproduce: any NUL
    /// in an explicit file falls back before byte #1, and so does a UTF-16 BOM
    /// (ripgrep transcodes those files). One read per unit of work.
    fn prescan(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, idx: usize, off: u64, mut head: [u8; 2]) -> Work {
        let Some(root) = self.roots.get(idx) else {
            self.phase = Phase::Target(0);
            return Work::Continue;
        };
        if root.kind != VfsKind::File {
            self.phase = Phase::Prescan { idx: idx + 1, off: 0, head: [0; 2] };
            return Work::Continue;
        }
        self.chunk.resize(READ_CHUNK, 0);
        charge(fuel, FUEL_VFS_OP);
        let n = match vfs.read_at(root.ino, off, &mut self.chunk) {
            Ok(n) => n.min(READ_CHUNK),
            Err(e) => return self.cap("VFS error on an operand", &root.display, errno_text(e)),
        };
        charge(fuel, n as u64 / 256);
        let chunk = self.chunk.get(..n).unwrap_or(&[]);
        for (k, &b) in chunk.iter().enumerate() {
            if let Some(slot) = usize::try_from(off).ok().and_then(|o| o.checked_add(k)).and_then(|at| head.get_mut(at)) {
                *slot = b;
            }
        }
        if off < 2 && (n == 0 || off + n as u64 >= 2) && matches!(head, [0xFF, 0xFE] | [0xFE, 0xFF]) {
            return self.cap("rg UTF-16 BOM file", &root.display, "UTF-16 file");
        }
        if chunk.contains(&0) {
            return self.cap("rg binary file named explicitly", &root.display, "binary file");
        }
        self.phase = if n == 0 { Phase::Prescan { idx: idx + 1, off: 0, head: [0; 2] } } else { Phase::Prescan { idx, off: off + n as u64, head } };
        Work::Continue
    }

    fn target(&mut self, fuel: &mut u64, idx: usize, out: &mut Out) -> Work {
        let Some(root) = self.roots.get(idx) else {
            self.phase = Phase::Done;
            return Work::Continue;
        };
        let (ino, kind, display) = (root.ino, root.kind, root.display.clone());
        charge(fuel, 1);
        // grep filters its operands by `--include`/`--exclude`/`--exclude-dir`.
        if !self.cfg.rg && (kind != VfsKind::Dir || self.explicit) {
            let rules = if kind == VfsKind::Dir { Rules::GrepDir(ExScan::default()) } else { Rules::GrepFile(ExScan::default()) };
            return self.run_check(fuel, Box::new(Check { idx, entry: None, display, full: String::new(), rules, whitelisted: false }), out);
        }
        if kind != VfsKind::Dir {
            self.open_file(ino, display, false, out);
            self.phase = Phase::Target(idx + 1);
            return Work::Continue;
        }
        self.start_walk(idx, ino, display)
    }

    fn start_walk(&mut self, idx: usize, ino: u64, display: String) -> Work {
        self.walker.start(ino, &display, "");
        self.ignores = IgnoreStack::new();
        self.prefix.clear();
        if self.cfg.rg && !self.cfg.no_ignore {
            self.phase = Phase::Load(LoadScope::new(ino, self.walk_budget()), Then::Root(idx));
            return Work::Continue;
        }
        if let Err(fb) = self.ignores.push_dir_scope(IgnoreScope::default()) {
            return self.cap(fb.reason, &display, fb.reason);
        }
        self.phase = Phase::Walk(idx);
        Work::Continue
    }

    /// What the next ignore scope may hold: the quota left by the active scopes
    /// and the `-g` overrides.
    fn walk_budget(&self) -> IgnoreBudget {
        let b = self.ignores.budget();
        IgnoreBudget { rules: b.rules, tokens: b.tokens.saturating_sub(self.cfg.overrides.token_count()) }
    }

    /// Continues with a scope whose load just finished.
    fn loaded(&mut self, scope: IgnoreScope, then: Then) -> Work {
        match then {
            Then::Root(idx) => {
                let ino = self.roots.get(idx).map_or(0, |r| r.ino);
                let (total_rules, total_tokens) = (scope.rule_count(), scope.token_count());
                let d = Discover { idx, child: ino, parent: None, after: None, chain: Vec::new(), scopes: Vec::new(), root_scope: scope, total_rules, total_tokens, seen: alloc::vec![ino] };
                self.phase = Phase::Discover(Box::new(d));
                Work::Continue
            }
            Then::Ancestor(mut d) => {
                // The load's budget kept these within the caps.
                d.total_rules += scope.rule_count();
                d.total_tokens += scope.token_count();
                d.scopes.push(scope);
                d.child = d.parent.take().unwrap_or(d.child);
                self.phase = Phase::Discover(d);
                Work::Continue
            }
            Then::Enter { idx, entry, display } => {
                self.phase = Phase::Walk(idx);
                self.enter(entry, scope, &display)
            }
        }
    }

    /// One step of parent discovery: a `..` lookup or one `readdir` batch.
    /// A VFS error, a bad batch, a `..` cycle or too many levels caps the
    /// session; a parent whose listing lacks the child (a mount point) ends
    /// discovery incomplete, as before.
    fn discover(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, mut d: Box<Discover>) -> Work {
        let idx = d.idx;
        let Some(parent) = d.parent else {
            if d.chain.len() >= MAX_WALK_DEPTH {
                return self.cap("walk depth exceeds MAX_WALK_DEPTH", &self.display_of(idx), "directory nesting too deep");
            }
            charge(fuel, FUEL_VFS_OP);
            return match vfs.lookup(d.child, "..") {
                // The filesystem root answers `..` with itself.
                Ok(meta) if meta.ino == d.child => self.finish_discovery(*d, true, idx),
                Ok(meta) if d.seen.contains(&meta.ino) => self.cap("parent cycle during discovery", &self.display_of(idx), "parent directory cycle"),
                Ok(meta) if meta.kind == VfsKind::Dir => {
                    d.seen.push(meta.ino);
                    d.parent = Some(meta.ino);
                    d.after = None;
                    self.phase = Phase::Discover(d);
                    Work::Continue
                }
                Ok(_) => self.cap("parent is not a directory", &self.display_of(idx), "parent is not a directory"),
                Err(e) if e == ENOENT => self.finish_discovery(*d, false, idx),
                Err(e) => self.cap("VFS error during discovery", &self.display_of(idx), errno_text(e)),
            };
        };
        charge(fuel, FUEL_VFS_OP);
        let entries = match vfs.readdir_after(parent, d.after.as_deref(), BATCH_SIZE) {
            Ok(entries) => entries,
            Err(e) => return self.cap("VFS error during discovery", &self.display_of(idx), errno_text(e)),
        };
        charge(fuel, entries.len() as u64);
        if !valid_batch(&entries, d.after.as_deref()) {
            return self.cap("invalid directory batch during discovery", &self.display_of(idx), errno_text(crate::EIO));
        }
        if entries.is_empty() {
            return self.finish_discovery(*d, false, idx);
        }
        if let Some(found) = entries.iter().find(|e| e.ino == d.child && e.kind == VfsKind::Dir) {
            d.chain.push(found.name.clone());
            let b = self.walk_budget();
            let budget = IgnoreBudget { rules: b.rules.saturating_sub(d.total_rules), tokens: b.tokens.saturating_sub(d.total_tokens) };
            self.phase = Phase::Load(LoadScope::new(parent, budget), Then::Ancestor(d));
        } else {
            d.after = entries.last().map(|e| e.name.clone());
            self.phase = Phase::Discover(d);
        }
        Work::Continue
    }

    fn finish_discovery(&mut self, mut d: Discover, complete: bool, idx: usize) -> Work {
        let display = self.display_of(idx);
        // One string for the root's path below the topmost ancestor found;
        // `ends[j]` is the length of the ancestor `n - 1 - j` levels up's prefix.
        let n = d.chain.len();
        let mut prefix = String::new();
        let mut ends: Vec<usize> = Vec::with_capacity(n);
        for name in d.chain.iter().rev() {
            prefix.push_str(name);
            prefix.push('/');
            ends.push(prefix.len());
        }
        let any_git = d.scopes.iter().any(|s| s.has_git) || d.root_scope.has_git;
        self.ignores.assume_git = !complete && !any_git;
        let mut scopes = core::mem::take(&mut d.scopes);
        for level in (1..=n).rev() {
            let Some(mut scope) = scopes.pop() else { break };
            scope.base_len = if level == n { 0 } else { ends.get(n - 1 - level).copied().unwrap_or(0) };
            if let Err(fb) = self.ignores.push_dir_scope(scope) {
                return self.cap(fb.reason, &display, fb.reason);
            }
        }
        self.prefix = prefix;
        let mut root_scope = core::mem::take(&mut d.root_scope);
        root_scope.base_len = self.prefix.len();
        if let Err(fb) = self.ignores.push_dir_scope(root_scope) {
            return self.cap(fb.reason, &display, fb.reason);
        }
        self.phase = Phase::Walk(idx);
        Work::Continue
    }

    fn walk(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, idx: usize, out: &mut Out) -> Work {
        self.phase = Phase::Walk(idx);
        match self.walker.next(vfs, fuel) {
            Err(WalkError::Vfs(e)) => {
                let path = self.walker.display.clone();
                self.cap("VFS error during the walk", &path, errno_text(e))
            }
            Err(WalkError::TooDeep) => {
                let path = self.walker.display.clone();
                self.cap("walk depth exceeds MAX_WALK_DEPTH", &path, "directory nesting too deep")
            }
            Ok(WalkStep::Progress) => Work::Continue,
            Ok(WalkStep::Left) => {
                self.ignores.pop_dir_scope();
                Work::Continue
            }
            Ok(WalkStep::Done) => {
                self.phase = Phase::Target(idx + 1);
                Work::Continue
            }
            Ok(WalkStep::Entry(entry)) => self.entry(fuel, idx, entry, out),
        }
    }

    fn entry(&mut self, fuel: &mut u64, idx: usize, entry: WalkEntry, out: &mut Out) -> Work {
        charge(fuel, 1);
        // Neither tool follows symlinks it meets during a walk.
        if entry.kind == VfsKind::Symlink {
            return Work::Continue;
        }
        let display = self.walker.child_display(&entry.name);
        let mut full = String::new();
        let rules = if self.cfg.rg {
            if self.cfg.max_depth.is_some_and(|m| entry.depth > m) {
                return Work::Continue;
            }
            if !self.cfg.no_ignore {
                full.push_str(&self.prefix);
                full.push_str(&self.walker.child_rel(&entry.name));
            }
            Rules::Overrides(RuleScan::default())
        } else if entry.kind == VfsKind::Dir {
            Rules::GrepDir(ExScan::default())
        } else {
            Rules::GrepFile(ExScan::default())
        };
        self.run_check(fuel, Box::new(Check { idx, entry: Some(entry), display, full, rules, whitelisted: false }), out)
    }

    fn run_check(&mut self, fuel: &mut u64, mut c: Box<Check>, out: &mut Out) -> Work {
        match self.check(fuel, &mut c) {
            None => {
                self.phase = Phase::Check(c);
                Work::Continue
            }
            Some(skip) => self.checked(*c, skip, out),
        }
    }

    /// Advances `c`'s filter checks: `Some(skip)` once decided, `None` once
    /// `fuel` ran out. rg follows ripgrep's `Ignore::matched` order: `-g`
    /// overrides decide outright; then ignore files, then `-t`/`-T`; hidden
    /// entries are skipped unless whitelisted, and ripgrep 15.2 counts a `-t`
    /// match as a whitelist (`rg -t rust` searches `src/.h.rs`). grep follows
    /// gnulib `exclude`: the last matching `--include`/`--exclude` decides; with
    /// none matching, the first option's opposite does. Walked names match
    /// anchored; operands also match after any `/`.
    fn check(&mut self, fuel: &mut u64, c: &mut Check) -> Option<bool> {
        let Check { entry, display, full, rules, whitelisted, .. } = c;
        let (name, anchored) = match entry.as_ref() {
            Some(e) => (e.name.as_str(), true),
            None => (display.as_str(), false),
        };
        let is_dir = entry.as_ref().is_some_and(|e| e.kind == VfsKind::Dir);
        loop {
            match rules {
                Rules::Overrides(scan) => {
                    let opath = display.strip_prefix("./").unwrap_or(display.as_str());
                    match self.cfg.overrides.matched_step(opath, is_dir, scan, &mut self.scratch, fuel)? {
                        IgnoreMatch::Ignore => return Some(true),
                        IgnoreMatch::Whitelist => return Some(false),
                        IgnoreMatch::None => {}
                    }
                    *rules = if self.cfg.no_ignore { Rules::Types(TypeScan::default()) } else { Rules::Ignores(StackScan::default()) };
                }
                Rules::Ignores(st) => {
                    match self.ignores.matched_step(full, is_dir, st, fuel)? {
                        IgnoreMatch::Ignore => return Some(true),
                        IgnoreMatch::Whitelist => *whitelisted = true,
                        IgnoreMatch::None => {}
                    }
                    *rules = Rules::Types(TypeScan::default());
                }
                Rules::Types(st) => {
                    match self.cfg.types.matched_step(name, is_dir, st, &mut self.scratch, fuel)? {
                        TypeMatch::Ignore => return Some(true),
                        TypeMatch::Whitelist => *whitelisted = true,
                        TypeMatch::None => {}
                    }
                    return Some(!*whitelisted && !self.cfg.hidden && name.starts_with('.'));
                }
                Rules::GrepFile(ex) => {
                    let include = &self.cfg.include;
                    let from_last = |k: usize| include.len().checked_sub(k + 1).and_then(|i| include.get(i));
                    let hit = exclude_step(include.len(), |k| from_last(k).map(|(g, _)| g), name, anchored, ex, &mut self.scratch, fuel)?;
                    return Some(match hit {
                        Some(k) => !from_last(k).is_some_and(|(_, include)| *include),
                        None => include.first().is_some_and(|(_, first_is_include)| *first_is_include),
                    });
                }
                Rules::GrepDir(ex) => {
                    let dirs = &self.cfg.exclude_dir;
                    return Some(exclude_step(dirs.len(), |k| dirs.get(k), name, anchored, ex, &mut self.scratch, fuel)?.is_some());
                }
            }
            if *fuel == 0 {
                return None;
            }
        }
    }

    /// Continues with an entry or operand whose filter checks decided `skip`.
    fn checked(&mut self, c: Check, skip: bool, out: &mut Out) -> Work {
        let Check { idx, entry, display, .. } = c;
        let Some(entry) = entry else {
            let (ino, kind) = self.roots.get(idx).map_or((0, VfsKind::File), |r| (r.ino, r.kind));
            if !skip && kind == VfsKind::Dir {
                return self.start_walk(idx, ino, display);
            }
            if !skip {
                self.open_file(ino, display, false, out);
            }
            self.phase = Phase::Target(idx + 1);
            return Work::Continue;
        };
        self.phase = Phase::Walk(idx);
        if skip {
            return Work::Continue;
        }
        if entry.kind != VfsKind::Dir {
            self.open_file(entry.ino, display, true, out);
            return Work::Continue;
        }
        if self.cfg.rg {
            if self.cfg.max_depth.is_some_and(|m| entry.depth >= m) {
                return Work::Continue;
            }
            if !self.cfg.no_ignore {
                self.phase = Phase::Load(LoadScope::new(entry.ino, self.walk_budget()), Then::Enter { idx, entry, display });
                return Work::Continue;
            }
        }
        self.enter(entry, IgnoreScope::default(), &display)
    }

    fn enter(&mut self, entry: WalkEntry, mut scope: IgnoreScope, display: &str) -> Work {
        if self.walker.enter(&entry).is_err() {
            return self.cap("walk depth exceeds MAX_WALK_DEPTH", display, "directory nesting too deep");
        }
        scope.base_len = self.prefix.len() + self.walker.rel.len() + 1;
        if let Err(fb) = self.ignores.push_dir_scope(scope) {
            return self.cap(fb.reason, display, fb.reason);
        }
        Work::Continue
    }

    fn open_file(&mut self, ino: u64, display: String, walked: bool, out: &mut Out) {
        if self.cfg.mode == OutMode::ListFiles {
            out.stdout.extend_from_slice(display.as_bytes());
            out.stdout.push(if self.cfg.null { 0 } else { b'\n' });
            self.listed_any = true;
            return;
        }
        self.scan = Some(FileScan::new(ino, display, self.with_filename, walked, &self.cfg));
    }

    /// One VFS call of a scope load; `Ok(true)` once `ls.scope` is complete.
    fn load_step(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, ls: &mut LoadScope) -> Result<bool, Fail> {
        if !matches!(ls.step, LoadStep::Parse(..)) {
            charge(fuel, FUEL_VFS_OP);
        }
        let next = match ls.step {
            LoadStep::Parse(which, pos) => return ls.parse(fuel, which, pos),
            LoadStep::Git => match vfs.lookup(ls.dir, ".git") {
                Ok(git) => {
                    ls.scope.has_git = true;
                    if git.kind == VfsKind::Dir {
                        LoadStep::GitInfo(git.ino)
                    } else {
                        LoadStep::Lookup(0)
                    }
                }
                Err(e) if e == ENOENT => LoadStep::Lookup(0),
                Err(e) => return Err(Fail::Vfs(e)),
            },
            // ripgrep also reads `.git/info/exclude`; the accelerator only accepts it empty.
            LoadStep::GitInfo(git) => match vfs.lookup(git, "info") {
                Ok(info) if info.kind == VfsKind::Dir => LoadStep::GitExclude(info.ino),
                Ok(_) => LoadStep::Lookup(0),
                Err(e) if e == ENOENT => LoadStep::Lookup(0),
                Err(e) => return Err(Fail::Vfs(e)),
            },
            LoadStep::GitExclude(info) => match lookup_file(vfs, info, "exclude")? {
                Some(ino) => LoadStep::Read(3, ino),
                None => LoadStep::Lookup(0),
            },
            LoadStep::Lookup(which) => {
                let name = IGNORE_NAMES.get(which as usize).copied().unwrap_or(".gitignore");
                match lookup_file(vfs, ls.dir, name)? {
                    Some(ino) => LoadStep::Read(which, ino),
                    None if which >= 2 => return Ok(true),
                    None => LoadStep::Lookup(which + 1),
                }
            }
            LoadStep::Read(which, ino) => {
                self.chunk.resize(READ_CHUNK, 0);
                let n = vfs.read_at(ino, ls.file.len() as u64, &mut self.chunk).map_err(Fail::Vfs)?.min(READ_CHUNK);
                if n == 0 {
                    LoadStep::Parse(which, 0)
                } else {
                    if ls.file.len() + n > MAX_IGNORE_FILE_BYTES {
                        return Err(Fail::Fallback("ignore file exceeds MAX_IGNORE_FILE_BYTES"));
                    }
                    ls.file.extend_from_slice(self.chunk.get(..n).unwrap_or(&[]));
                    LoadStep::Read(which, ino)
                }
            }
        };
        ls.step = next;
        Ok(false)
    }
}

impl LoadScope {
    fn new(dir: u64, budget: IgnoreBudget) -> Box<LoadScope> {
        Box::new(LoadScope { dir, step: LoadStep::Git, scope: IgnoreScope::default(), file: Vec::new(), budget })
    }

    /// Parses ignore file `which` from byte `pos`, line by line until `fuel`
    /// runs out (at least one line); each rule is charged to the budget before
    /// it is kept. `Ok(true)` once the scope is complete.
    fn parse(&mut self, fuel: &mut u64, which: u8, mut pos: usize) -> Result<bool, Fail> {
        let mut progressed = false;
        loop {
            if pos >= self.file.len() {
                self.file = Vec::new();
                if which == 2 {
                    return Ok(true);
                }
                // ripgrep also reads `.git/info/exclude` (3), then the ignore files.
                self.step = LoadStep::Lookup(if which == 3 { 0 } else { which + 1 });
                return Ok(false);
            }
            if progressed && *fuel == 0 {
                self.step = LoadStep::Parse(which, pos);
                return Ok(false);
            }
            progressed = true;
            let rest = self.file.get(pos..).unwrap_or(&[]);
            let len = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
            let line = String::from_utf8_lossy(rest.get(..len).unwrap_or(&[]));
            let rule = parse_ignore_line_bounded(&line, &mut self.budget).map_err(|fb| Fail::Fallback(fb.reason))?;
            charge(fuel, 1 + (len + rule.as_ref().map_or(0, |r| r.glob.token_count())) as u64 / 64);
            pos += len + 1;
            let Some(rule) = rule else { continue };
            match which {
                0 => self.scope.rgignore.push(rule),
                1 => self.scope.ignore.push(rule),
                2 => self.scope.gitignore.push(rule),
                _ => return Err(Fail::Fallback("non-empty .git/info/exclude")),
            }
        }
    }
}

/// Where a resumable [`exclude_step`] stands: the glob, the start of the part
/// of the name being tried and that match.
#[derive(Default)]
struct ExScan {
    glob: usize,
    from: usize,
    run: GlobRun,
}

/// gnulib's `exclude` match of `name` against `count` globs taken in order
/// from `get` (unanchored names also after any `/`): `Some(Some(k))` for the
/// first that matches, `Some(None)` for none, `None` once `fuel` ran out
/// (resume with the same `ex` and untouched `scratch`).
fn exclude_step<'g>(count: usize, get: impl Fn(usize) -> Option<&'g Glob>, name: &str, anchored: bool, ex: &mut ExScan, scratch: &mut GlobScratch, fuel: &mut u64) -> Option<Option<usize>> {
    loop {
        if ex.glob >= count {
            *ex = ExScan::default();
            return Some(None);
        }
        if let Some(glob) = get(ex.glob) {
            if glob.match_step(name.get(ex.from..).unwrap_or(""), &mut ex.run, scratch, fuel)? {
                let k = ex.glob;
                *ex = ExScan::default();
                return Some(Some(k));
            }
        }
        let bytes = name.as_bytes();
        let next = if anchored { None } else { (ex.from..bytes.len()).find(|&i| bytes.get(i) == Some(&b'/') && bytes.get(i + 1) != Some(&b'/')) };
        match next {
            Some(i) => ex.from = i + 1,
            None => (ex.glob, ex.from) = (ex.glob + 1, 0),
        }
        if *fuel == 0 {
            return None;
        }
    }
}

/// The inode of a regular file `name` in `dir`, or `None` when it does not exist.
fn lookup_file(vfs: &mut dyn ReadOnlyVfs, dir: u64, name: &str) -> Result<Option<u64>, Fail> {
    match vfs.lookup(dir, name) {
        Ok(meta) => match meta.kind {
            VfsKind::File => Ok(Some(meta.ino)),
            VfsKind::Dir => Err(Fail::Fallback("ignore file is a directory")),
            VfsKind::Symlink => Err(Fail::Fallback("ignore file is a symlink")),
        },
        Err(e) if e == ENOENT => Ok(None),
        Err(e) => Err(Fail::Vfs(e)),
    }
}

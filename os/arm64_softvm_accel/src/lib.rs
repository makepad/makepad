//! `softvm.accel`: a zero-escape, `no_std` accelerator for the read-only search
//! tools coding agents run most (`rg`, `grep -r`, `find`) inside the arm64 soft VM.
//!
//! The crate has no dependencies and reads only through [`ReadOnlyVfs`], so the
//! crate graph itself keeps it from naming `std::fs` or any host path. Every
//! session parses and validates its whole command line before it emits byte #1;
//! anything it cannot reproduce exactly returns [`AccelFallback`] and the guest
//! shim runs the real `/usr/bin/<tool>` instead. Work is resumable and fuel
//! metered, and stdout is credit gated, so a session never blocks the VM loop.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

pub mod glob;
mod ignore;
pub mod regex_nfa;
pub mod regex_class;
pub mod regex_parse;
pub mod unicode_tables;
mod search_args;
mod search_core;
mod tool_find;
mod tool_search;
mod walk;

pub const MAX_PATTERN_BYTES: usize = 16 * 1024;
pub const MAX_NESTING_DEPTH: usize = 64;
pub const MAX_NFA_INSTS: usize = 4_096;
pub const MAX_IGNORE_RULES: usize = 4_096;
/// Glob tokens (class ranges included) the `rg -g` overrides and the ignore
/// files active along a walk, plus the one loading, may hold together.
pub const MAX_IGNORE_TOKENS: usize = 65_536;
pub const MAX_IGNORE_FILE_BYTES: usize = 256 * 1024;
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
pub const MAX_CONTEXT_LINES: usize = 1_000;
pub const MAX_WALK_DEPTH: usize = 1_024;
pub const MAX_STDERR_BYTES: usize = 64 * 1024;
pub const MAX_CONCURRENT_SESSIONS: usize = 64;
pub const DEFAULT_INITIAL_CREDIT: u32 = 64 * 1024;
pub const MAX_CREDIT_CAP: u32 = 4 * 1024 * 1024;
pub const MAX_EMIT_CHUNK: usize = 16 * 1024;

/// Fuel charged for one VFS call (`getattr`, `lookup`, `readdir_after`, `read_at`, `readlink`).
pub(crate) const FUEL_VFS_OP: u64 = 8;

pub(crate) fn charge(fuel: &mut u64, amount: u64) {
    *fuel = fuel.saturating_sub(amount);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfsKind {
    File,
    Dir,
    Symlink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VfsMeta {
    pub ino: u64,
    pub kind: VfsKind,
    pub size: u64,
    pub mode: u32,
    pub mtime_ns: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfsDirEntry {
    pub ino: u64,
    pub kind: VfsKind,
    pub name: String,
}

/// Errors are negative POSIX errnos (e.g. `-2` = `-ENOENT`, `-20` = `-ENOTDIR`),
/// matching `CowOverlayFs` in Plan §3.4.
/// `readdir_after(dir_ino, after_name, max_entries)` returns entries in strictly
/// ascending UTF-8 byte order (`entry.name > after_name`), excluding `.` and `..`.
///
/// `lookup(dir, "..")` should return the parent directory (the root answers with
/// itself): `rg` uses it to find the `.gitignore`/`.ignore` files of the parents
/// of its search roots, as ripgrep does. A VFS that answers it with an error
/// only loses those parent rules.
pub trait ReadOnlyVfs {
    fn getattr(&mut self, ino: u64) -> Result<VfsMeta, i32>;
    fn lookup(&mut self, parent: u64, name: &str) -> Result<VfsMeta, i32>;
    fn readdir_after(&mut self, dir_ino: u64, after_name: Option<&str>, max_entries: usize) -> Result<Vec<VfsDirEntry>, i32>;
    fn read_at(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32>;
    fn readlink(&mut self, ino: u64) -> Result<String, i32>;
}

pub(crate) const ENOENT: i32 = -2;
pub(crate) const EIO: i32 = -5;

/// Text for a negative errno in a tool's error message.
pub(crate) fn errno_text(err: i32) -> &'static str {
    match err {
        -1 => "Operation not permitted",
        -2 => "No such file or directory",
        -5 => "Input/output error",
        -13 => "Permission denied",
        -20 => "Not a directory",
        -21 => "Is a directory",
        -40 => "Too many levels of symbolic links",
        _ => "Input/output error",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccelTool {
    Ripgrep = 1,
    Grep = 2,
    Find = 3,
}

impl AccelTool {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Ripgrep),
            2 => Some(Self::Grep),
            3 => Some(Self::Find),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccelTarget {
    pub ino: u64,
    pub display: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccelRequest {
    pub tool: AccelTool,
    pub cwd_ino: u64,
    /// Raw `argv[1..]` (no program name; full flags, patterns, and explicit path args intact).
    pub args: Vec<String>,
    /// Pre-statted by guest shim (`st_dev == workspace_dev`), matching parsed path args 1-to-1.
    pub targets: Vec<AccelTarget>,
    pub stdin_is_tty: bool,
    pub stdout_is_tty: bool,
    pub stdin_is_pipe_or_file: bool,
    pub locale: String,
    pub has_external_ignore_cfg: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccelFallback {
    pub reason: &'static str,
}

impl AccelFallback {
    pub const fn new(reason: &'static str) -> Self {
        Self { reason }
    }
}

impl fmt::Display for AccelFallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "softvm.accel fallback: {}", self.reason)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccelStep {
    NeedMoreFuel,
    WaitingForCredit,
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// HARD INVARIANT: may ONLY be returned while no non-empty `Stdout` or
    /// `Stderr` has been returned from `step()`. Moves the session to a terminal state.
    Fallback(AccelFallback),
    Done(i32), // exact POSIX exit code 0, 1, or 2
}

/// Locales whose `LC_CTYPE` behaviour the engines reproduce.
fn locale_supported(locale: &str) -> bool {
    matches!(locale, "" | "C" | "POSIX" | "C.UTF-8" | "en_US.UTF-8")
}

/// Most arguments (and their total bytes) one request may carry.
pub(crate) const MAX_ARGS: usize = 4_096;
pub(crate) const MAX_ARG_BYTES: usize = 256 * 1024;

/// Bounds the request before anything is parsed, cloned or compiled.
fn check_ingress(req: &AccelRequest) -> Result<(), AccelFallback> {
    if req.args.len() > MAX_ARGS || req.targets.len() > MAX_ARGS {
        return Err(AccelFallback::new("arguments exceed cap"));
    }
    let mut total: usize = 0;
    for text in req.args.iter().chain(req.targets.iter().map(|t| &t.display)) {
        if text.as_bytes().contains(&0) {
            return Err(AccelFallback::new("NUL in argument"));
        }
        total = total.saturating_add(text.len());
    }
    if total > MAX_ARG_BYTES {
        return Err(AccelFallback::new("arguments exceed cap"));
    }
    Ok(())
}

/// Checks the shim's pre-statted targets against the path operands parsed from `args`.
pub(crate) fn check_targets(paths: &[String], targets: &[AccelTarget]) -> Result<(), AccelFallback> {
    let mismatch = AccelFallback::new("target/arg mismatch");
    if paths.len() != targets.len() {
        return Err(mismatch);
    }
    for (path, target) in paths.iter().zip(targets.iter()) {
        if *path != target.display || path.is_empty() {
            return Err(mismatch);
        }
    }
    Ok(())
}

/// `parent/name`, as GNU fts and ripgrep join paths (no doubled `/`).
pub(crate) fn join_path(parent: &str, name: &str) -> String {
    let mut out = String::with_capacity(parent.len() + name.len() + 1);
    out.push_str(parent);
    if !parent.is_empty() && !parent.ends_with('/') {
        out.push('/');
    }
    out.push_str(name);
    out
}

pub(crate) fn push_decimal(out: &mut Vec<u8>, mut value: u64) {
    let mut digits = [0u8; 20];
    let mut len = 0;
    loop {
        if let Some(slot) = digits.get_mut(len) {
            *slot = b'0' + (value % 10) as u8;
        }
        len += 1;
        value /= 10;
        if value == 0 || len >= digits.len() {
            break;
        }
    }
    while len > 0 {
        len -= 1;
        if let Some(&d) = digits.get(len) {
            out.push(d);
        }
    }
}

/// Output produced by one unit of engine work; stderr is bounded per session.
/// Engines append to `stdout`; the session drains it through a read cursor.
pub(crate) struct Out {
    pub stdout: Vec<u8>,
    stdout_pos: usize,
    pub stderr: Vec<u8>,
    stderr_left: usize,
}

/// Drained stdout is compacted once the cursor passes this many bytes.
const STDOUT_COMPACT: usize = 64 * 1024;

impl Out {
    fn new() -> Self {
        Out { stdout: Vec::new(), stdout_pos: 0, stderr: Vec::new(), stderr_left: MAX_STDERR_BYTES }
    }

    pub fn err(&mut self, msg: &[u8]) {
        let take = msg.len().min(self.stderr_left);
        if let Some(part) = msg.get(..take) {
            self.stderr.extend_from_slice(part);
        }
        self.stderr_left -= take;
    }

    /// Stdout bytes produced but not yet handed out.
    pub fn pending_stdout(&self) -> usize {
        self.stdout.len().saturating_sub(self.stdout_pos)
    }

    /// Engines stop producing once a full chunk waits, so pending output stays bounded.
    pub fn full(&self) -> bool {
        self.pending_stdout() >= MAX_EMIT_CHUNK
    }

    fn take_stdout(&mut self, n: usize) -> Vec<u8> {
        let end = self.stdout_pos.saturating_add(n).min(self.stdout.len());
        let chunk = self.stdout.get(self.stdout_pos..end).map(|c| c.to_vec()).unwrap_or_default();
        self.stdout_pos = end;
        if self.stdout_pos >= self.stdout.len() {
            self.stdout.clear();
            self.stdout_pos = 0;
        } else if self.stdout_pos >= STDOUT_COMPACT {
            self.stdout.drain(..self.stdout_pos);
            self.stdout_pos = 0;
        }
        chunk
    }

    fn discard(&mut self) {
        self.stdout.clear();
        self.stdout_pos = 0;
        self.stderr.clear();
    }
}

/// Result of one unit of engine work.
pub(crate) enum Work {
    Continue,
    Finished(i32),
    /// A cap or VFS error found mid-run: fallback before byte #1, else `message` + exit `code`.
    Cap { reason: &'static str, message: Vec<u8>, code: i32 },
}

enum Engine {
    Search(tool_search::SearchEngine),
    Find(tool_find::FindEngine),
}

#[derive(Clone, Copy)]
enum Terminal {
    Done(i32),
    Fallback(AccelFallback),
}

/// One resumable tool invocation.
pub struct AccelSession {
    engine: Engine,
    credit: u32,
    out: Out,
    emitted_output: bool,
    finished: Option<i32>,
    terminal: Option<Terminal>,
}

impl AccelSession {
    /// Parses flags, validates caps/locale/regex BEFORE emitting byte #1.
    /// Uses `DEFAULT_INITIAL_CREDIT` (64 KiB).
    /// Returns `Err(AccelFallback)` -> guest shim transparently `execv("/usr/bin/<tool>")`.
    pub fn start(req: AccelRequest) -> Result<Self, AccelFallback> {
        Self::start_with_credit(req, DEFAULT_INITIAL_CREDIT)
    }

    /// Same as `start`, with caller-chosen initial credit (including `0`, capped at `MAX_CREDIT_CAP`).
    pub fn start_with_credit(req: AccelRequest, initial_credit: u32) -> Result<Self, AccelFallback> {
        if !locale_supported(&req.locale) {
            return Err(AccelFallback::new("unsupported locale"));
        }
        check_ingress(&req)?;
        let engine = match req.tool {
            AccelTool::Ripgrep | AccelTool::Grep => Engine::Search(tool_search::SearchEngine::new(&req)?),
            AccelTool::Find => Engine::Find(tool_find::FindEngine::new(&req)?),
        };
        Ok(Self {
            engine,
            credit: initial_credit.min(MAX_CREDIT_CAP),
            out: Out::new(),
            emitted_output: false,
            finished: None,
            terminal: None,
        })
    }

    pub fn add_credit(&mut self, bytes: u32) {
        self.credit = self.credit.saturating_add(bytes).min(MAX_CREDIT_CAP);
    }

    /// Stdout bytes produced but not yet returned by `step`.
    pub fn pending_stdout(&self) -> usize {
        self.out.pending_stdout()
    }

    pub fn step(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64) -> AccelStep {
        loop {
            match self.terminal {
                Some(Terminal::Done(code)) => return AccelStep::Done(code),
                Some(Terminal::Fallback(fb)) => return AccelStep::Fallback(fb),
                None => {}
            }
            let pending = self.out.pending_stdout();
            if pending > 0 {
                if self.credit == 0 {
                    return AccelStep::WaitingForCredit;
                }
                let window = (self.credit as usize).min(MAX_EMIT_CHUNK);
                // A full window never waits for more engine work.
                if self.finished.is_some() || *fuel == 0 || pending >= window {
                    let chunk = self.out.take_stdout(window);
                    self.credit -= chunk.len() as u32;
                    self.emitted_output = true;
                    return AccelStep::Stdout(chunk);
                }
            } else if !self.out.stderr.is_empty() {
                self.emitted_output = true;
                return AccelStep::Stderr(core::mem::take(&mut self.out.stderr));
            } else if let Some(code) = self.finished {
                self.terminal = Some(Terminal::Done(code));
                continue;
            }
            if self.finished.is_some() {
                continue;
            }
            if *fuel == 0 {
                return AccelStep::NeedMoreFuel;
            }
            let work = match &mut self.engine {
                Engine::Search(engine) => engine.work(vfs, fuel, &mut self.out),
                Engine::Find(engine) => engine.work(vfs, fuel, &mut self.out),
            };
            match work {
                Work::Continue => {}
                Work::Finished(code) => self.finished = Some(code),
                Work::Cap { reason, message, code } => {
                    if self.emitted_output {
                        self.out.err(&message);
                        self.finished = Some(code);
                    } else {
                        self.out.discard();
                        let fb = AccelFallback::new(reason);
                        self.terminal = Some(Terminal::Fallback(fb));
                        return AccelStep::Fallback(fb);
                    }
                }
            }
        }
    }
}

/// Multiplexes concurrent sessions (stream ids) with round-robin stepping.
pub struct AccelRunner {
    sessions: BTreeMap<u32, AccelSession>,
    cursor: Option<u32>,
}

impl Default for AccelRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl AccelRunner {
    pub fn new() -> Self {
        Self { sessions: BTreeMap::new(), cursor: None }
    }

    /// Rejects duplicate `stream_id` or `len() >= MAX_CONCURRENT_SESSIONS` with `Err(AccelFallback)`.
    pub fn open(&mut self, stream_id: u32, req: AccelRequest, initial_credit: u32) -> Result<(), AccelFallback> {
        if self.sessions.contains_key(&stream_id) {
            return Err(AccelFallback::new("duplicate stream id"));
        }
        if self.sessions.len() >= MAX_CONCURRENT_SESSIONS {
            return Err(AccelFallback::new("too many concurrent sessions"));
        }
        let session = AccelSession::start_with_credit(req, initial_credit)?;
        self.sessions.insert(stream_id, session);
        Ok(())
    }

    /// Silent no-op on unknown/finished `stream_id` (late frames after `Done`/`cancel`).
    pub fn add_credit(&mut self, stream_id: u32, bytes: u32) {
        if let Some(session) = self.sessions.get_mut(&stream_id) {
            session.add_credit(bytes);
        }
    }

    pub fn cancel(&mut self, stream_id: u32) -> bool {
        self.sessions.remove(&stream_id).is_some()
    }

    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Round-robin across active sessions, skipping credit-stalled ones so one
    /// stalled stream never blocks the others. Returns `WaitingForCredit` only
    /// when every session waits on credit, and `None` only when empty. A session
    /// is removed as soon as it returns `Done(_)` or `Fallback(_)`.
    pub fn step(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64) -> Option<(u32, AccelStep)> {
        let mut order: Vec<u32> = Vec::with_capacity(self.sessions.len());
        match self.cursor {
            Some(cursor) => {
                order.extend(self.sessions.range(cursor.saturating_add(1)..).map(|(id, _)| *id).filter(|id| *id > cursor));
                order.extend(self.sessions.range(..=cursor).map(|(id, _)| *id));
            }
            None => order.extend(self.sessions.keys().copied()),
        }
        let first = *order.first()?;
        for id in order {
            let Some(session) = self.sessions.get_mut(&id) else { continue };
            let step = session.step(vfs, fuel);
            match step {
                AccelStep::WaitingForCredit => continue,
                AccelStep::Done(_) | AccelStep::Fallback(_) => {
                    self.sessions.remove(&id);
                    self.cursor = Some(id);
                    return Some((id, step));
                }
                _ => {
                    self.cursor = Some(id);
                    return Some((id, step));
                }
            }
        }
        Some((first, AccelStep::WaitingForCredit))
    }
}

//! std::process (unix half, selected by process.rs): exit/abort/id and Command over posix_spawnp (+ poll for output()).

use alloc::ffi::CString;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_short, c_void};
use core::fmt;

use crate::ffi::{OsStr, OsString};
use crate::fs::File;
use crate::io::{self, Read, Write};
use crate::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use crate::path::Path;
use crate::sys;

pub fn id() -> u32 {
    unsafe { sys::getpid() as u32 }
}

pub fn exit(code: i32) -> ! {
    crate::io::cleanup();
    unsafe { sys::exit(code) }
}

pub fn abort() -> ! {
    unsafe { sys::abort() }
}

// ---- Stdio

enum StdioKind {
    Inherit,
    Null,
    Piped,
    Fd(OwnedFd),
    /// this process's own stdout or stderr (real std's StaticFd): the child's stream goes where it goes
    Static(RawFd),
}

pub struct Stdio(StdioKind);

impl Stdio {
    pub fn piped() -> Stdio {
        Stdio(StdioKind::Piped)
    }
    pub fn inherit() -> Stdio {
        Stdio(StdioKind::Inherit)
    }
    pub fn null() -> Stdio {
        Stdio(StdioKind::Null)
    }
}

impl From<File> for Stdio {
    fn from(f: File) -> Stdio {
        Stdio(StdioKind::Fd(OwnedFd::from(f)))
    }
}

impl From<io::Stdout> for Stdio {
    fn from(_: io::Stdout) -> Stdio {
        Stdio(StdioKind::Static(1))
    }
}
impl From<io::Stderr> for Stdio {
    fn from(_: io::Stderr) -> Stdio {
        Stdio(StdioKind::Static(2))
    }
}

impl From<io::PipeReader> for Stdio {
    fn from(p: io::PipeReader) -> Stdio {
        Stdio::from(OwnedFd::from(p))
    }
}
impl From<io::PipeWriter> for Stdio {
    fn from(p: io::PipeWriter) -> Stdio {
        Stdio::from(OwnedFd::from(p))
    }
}
impl From<OwnedFd> for Stdio {
    fn from(fd: OwnedFd) -> Stdio {
        Stdio(StdioKind::Fd(fd))
    }
}
impl FromRawFd for Stdio {
    unsafe fn from_raw_fd(fd: RawFd) -> Stdio {
        Stdio(StdioKind::Fd(OwnedFd::from_raw_fd(fd)))
    }
}

impl fmt::Debug for Stdio {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Stdio").finish_non_exhaustive()
    }
}

// ---- ExitStatus / Output

#[derive(PartialEq, Eq, Clone, Copy)]
pub struct ExitStatus(c_int); // raw wait status

impl ExitStatus {
    pub fn success(&self) -> bool {
        self.code() == Some(0)
    }
    pub fn code(&self) -> Option<i32> {
        if self.0 & 0x7f == 0 {
            Some((self.0 >> 8) & 0xff)
        } else {
            None
        }
    }
    pub(crate) fn signal_number(&self) -> Option<i32> {
        let sig = self.0 & 0x7f;
        if sig != 0 && sig != 0x7f {
            Some(sig)
        } else {
            None
        }
    }
    pub fn exit_ok(&self) -> Result<(), ExitStatusError> {
        if self.success() {
            Ok(())
        } else {
            Err(ExitStatusError(*self))
        }
    }
    pub(crate) fn raw(&self) -> c_int {
        self.0
    }
    pub(crate) fn from_raw_status(raw: c_int) -> ExitStatus {
        ExitStatus(raw)
    }
}

impl Default for ExitStatus {
    fn default() -> ExitStatus {
        ExitStatus(0)
    }
}

impl fmt::Debug for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "ExitStatus(unix_wait_status({}))", self.0)
    }
}

fn signal_name(sig: i32) -> &'static str {
    match sig {
        1 => " (SIGHUP)",
        2 => " (SIGINT)",
        3 => " (SIGQUIT)",
        4 => " (SIGILL)",
        5 => " (SIGTRAP)",
        6 => " (SIGABRT)",
        8 => " (SIGFPE)",
        9 => " (SIGKILL)",
        11 => " (SIGSEGV)",
        13 => " (SIGPIPE)",
        14 => " (SIGALRM)",
        15 => " (SIGTERM)",
        _ => "",
    }
}

impl fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.code() {
            Some(code) => write!(f, "exit status: {}", code),
            None => match self.signal_number() {
                Some(sig) => {
                    if self.0 & 0x80 != 0 {
                        write!(f, "signal: {}{} (core dumped)", sig, signal_name(sig))
                    } else {
                        write!(f, "signal: {}{}", sig, signal_name(sig))
                    }
                }
                None => write!(f, "unrecognised wait status: {} {:#x}", self.0, self.0),
            },
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ExitStatusError(ExitStatus);

impl ExitStatusError {
    pub fn code(&self) -> Option<i32> {
        self.0.code()
    }
    pub fn into_status(&self) -> ExitStatus {
        self.0
    }
}

impl fmt::Display for ExitStatusError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "process exited unsuccessfully: {}", self.0)
    }
}

impl core::error::Error for ExitStatusError {}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ExitCode(u8);

impl ExitCode {
    pub const SUCCESS: ExitCode = ExitCode(0);
    pub const FAILURE: ExitCode = ExitCode(1);
    pub fn exit_process(self) -> ! {
        exit(self.0 as i32)
    }
}

impl ExitCode {
    #[doc(hidden)]
    pub fn to_i32(self) -> i32 {
        self.0 as i32
    }
}

/// rustc library/std/src/process.rs: what `fn main` may return.
#[lang = "termination"]
pub trait Termination {
    fn report(self) -> ExitCode;
}

impl Termination for () {
    fn report(self) -> ExitCode {
        ExitCode::SUCCESS
    }
}

impl Termination for ! {
    fn report(self) -> ExitCode {
        self
    }
}

impl Termination for ExitCode {
    fn report(self) -> ExitCode {
        self
    }
}

impl<T: Termination, E: fmt::Debug> Termination for Result<T, E> {
    fn report(self) -> ExitCode {
        match self {
            Ok(val) => val.report(),
            Err(err) => {
                eprintln!("Error: {:?}", err);
                ExitCode::FAILURE
            }
        }
    }
}

/// `makepad run` calls this instead of `main` when main returns a value (rustc rt.rs lang_start:
/// `main().report().to_i32()` becomes the process exit status).
#[doc(hidden)]
pub fn __relax_lang_start<T: Termination>(main: fn() -> T) {
    let code = main().report().to_i32();
    if code != 0 {
        exit(code)
    }
}

impl From<u8> for ExitCode {
    fn from(c: u8) -> ExitCode {
        ExitCode(c)
    }
}

#[derive(PartialEq, Eq, Clone)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl fmt::Debug for Output {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut d = f.debug_struct("Output");
        d.field("status", &self.status);
        match core::str::from_utf8(&self.stdout) {
            Ok(s) => d.field("stdout", &s),
            Err(_) => d.field("stdout", &self.stdout),
        };
        match core::str::from_utf8(&self.stderr) {
            Ok(s) => d.field("stderr", &s),
            Err(_) => d.field("stderr", &self.stderr),
        };
        d.finish()
    }
}

// ---- Command

pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    env_clear: bool,
    env: Vec<(OsString, Option<OsString>)>,
    cwd: Option<OsString>,
    stdin: Option<Stdio>,
    stdout: Option<Stdio>,
    stderr: Option<Stdio>,
    pgroup: Option<sys::pid_t>,
    /// CommandExt::uid / gid: the child's user and group, set before its exec
    uid: Option<sys::uid_t>,
    gid: Option<sys::gid_t>,
    /// CommandExt::pre_exec closures, run in the child between fork and exec
    closures: Vec<PreExec>,
}

impl Command {
    pub fn new<S: AsRef<OsStr>>(program: S) -> Command {
        let program = program.as_ref().to_os_string();
        Command { args: alloc::vec![program.clone()], program, env_clear: false, env: Vec::new(), cwd: None, stdin: None, stdout: None, stderr: None, pgroup: None, uid: None, gid: None, closures: Vec::new() }
    }
    pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Command {
        self.args.push(arg.as_ref().to_os_string());
        self
    }
    pub fn args<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&mut self, args: I) -> &mut Command {
        for a in args {
            self.arg(a);
        }
        self
    }
    pub fn env<K: AsRef<OsStr>, V: AsRef<OsStr>>(&mut self, key: K, val: V) -> &mut Command {
        self.set_env(key.as_ref().to_os_string(), Some(val.as_ref().to_os_string()));
        self
    }
    pub fn envs<I: IntoIterator<Item = (K, V)>, K: AsRef<OsStr>, V: AsRef<OsStr>>(&mut self, vars: I) -> &mut Command {
        for (k, v) in vars {
            self.env(k, v);
        }
        self
    }
    pub fn env_remove<K: AsRef<OsStr>>(&mut self, key: K) -> &mut Command {
        self.set_env(key.as_ref().to_os_string(), None);
        self
    }
    pub fn env_clear(&mut self) -> &mut Command {
        self.env_clear = true;
        self.env.clear();
        self
    }
    fn set_env(&mut self, key: OsString, val: Option<OsString>) {
        let mut i = 0;
        while i < self.env.len() {
            if self.env[i].0 == key {
                self.env[i].1 = val;
                return;
            }
            i += 1;
        }
        self.env.push((key, val));
    }
    pub fn current_dir<P: AsRef<Path>>(&mut self, dir: P) -> &mut Command {
        self.cwd = Some(dir.as_ref().as_os_str().to_os_string());
        self
    }
    pub fn stdin<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Command {
        self.stdin = Some(cfg.into());
        self
    }
    pub fn stdout<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Command {
        self.stdout = Some(cfg.into());
        self
    }
    pub fn stderr<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Command {
        self.stderr = Some(cfg.into());
        self
    }
    pub fn get_program(&self) -> &OsStr {
        &self.program
    }
    /// The arguments after the program (std: `get_args`).
    pub fn get_args(&self) -> CommandArgs<'_> {
        CommandArgs { inner: self.args[1..].iter() }
    }
    /// The variables set or removed explicitly, in key order (std keeps them in a BTreeMap).
    pub fn get_envs(&self) -> CommandEnvs<'_> {
        let mut v: Vec<(&OsStr, Option<&OsStr>)> = self.env.iter().map(|(k, x)| (k.as_os_str(), x.as_deref())).collect();
        v.sort_by(|a, b| a.0.cmp(b.0));
        CommandEnvs { inner: v.into_iter() }
    }
    pub fn get_current_dir(&self) -> Option<&Path> {
        self.cwd.as_ref().map(|d| Path::new(d))
    }
    pub(crate) fn set_arg0(&mut self, arg0: &OsStr) {
        self.args[0] = arg0.to_os_string();
    }
    pub(crate) fn set_pgroup(&mut self, pgroup: sys::pid_t) {
        self.pgroup = Some(pgroup);
    }
    pub(crate) fn set_uid(&mut self, uid: sys::uid_t) {
        self.uid = Some(uid);
    }
    pub(crate) fn set_gid(&mut self, gid: sys::gid_t) {
        self.gid = Some(gid);
    }
    /// real std (sys/process/unix/unix.rs do_exec): the group, then the user; root dropping to
    /// another user also drops its supplementary groups (an EPERM there, no CAP_SETGID, is not
    /// an error). Runs in the child, or in this process before CommandExt::exec.
    unsafe fn set_ids(&self) -> io::Result<()> {
        if let Some(gid) = self.gid {
            if setgid(gid) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if let Some(uid) = self.uid {
            if sys::getuid() == 0 && setgroups(0, core::ptr::null()) != 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(EPERM) {
                    return Err(e);
                }
            }
            if setuid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    pub(crate) fn add_pre_exec(&mut self, f: alloc::boxed::Box<dyn FnMut() -> io::Result<()> + Send + Sync>, run: unsafe fn(*mut u8) -> io::Result<()>) {
        self.closures.push(PreExec { f, run });
    }

    pub fn spawn(&mut self) -> io::Result<Child> {
        self.spawn_with(Stdio(StdioKind::Inherit))
    }

    pub fn output(&mut self) -> io::Result<Output> {
        let mut child = self.spawn_with(Stdio(StdioKind::Piped))?;
        drop(child.stdin.take());
        let (out, err) = read2(child.stdout.take(), child.stderr.take())?;
        let status = child.wait()?;
        Ok(Output { status, stdout: out, stderr: err })
    }

    pub fn status(&mut self) -> io::Result<ExitStatus> {
        let mut child = self.spawn_with(Stdio(StdioKind::Inherit))?;
        child.wait()
    }

    /// real std's `env_saw_path() && !program_is_path()`: the Command's own PATH (set, removed,
    /// or the environment cleared) has to find a bare program name. posix_spawnp would search
    /// this process's PATH, so such a Command forks and execvp's with its environment in place.
    fn searches_own_path(&self) -> bool {
        (self.env_clear || self.env.iter().any(|(k, _)| k.as_encoded_bytes() == b"PATH")) && !self.program.as_encoded_bytes().contains(&b'/')
    }

    /// real std's posix_spawn on Apple (sys/process/unix/unix.rs, ProgramKind::Relative): a
    /// current_dir with a relative program ("./x", "../x": a '/' but not at its start) forks, since
    /// macOS's posix_spawn with posix_spawn_file_actions_addchdir_np can run such a program yet
    /// return ENOENT
    fn apple_relative_with_cwd(&self, prog: &[u8]) -> bool {
        cfg!(target_vendor = "apple") && self.cwd.is_some() && !prog.starts_with(b"/") && prog.contains(&b'/')
    }

    /// The child's environment, as the host's policy gives it (relax-base progenv.rs `child_env`):
    /// under `makepad run` a run of this program again (`self_exec`) gets the host's settings for
    /// its host and the program's own values apart; any other child the program's view. `dir`: where
    /// the child runs; `host`: this std's plumbing values for the child's host.
    fn envp(&self, self_exec: bool, dir: &ChildDir, host: &[(OsString, OsString)]) -> io::Result<Vec<CString>> {
        let mut edits: Vec<u8> = Vec::new();
        for (k, v) in &self.env {
            wire_push(&mut edits, k.as_encoded_bytes(), v.as_ref().map(|v| v.as_encoded_bytes()));
        }
        let mut plumbing: Vec<u8> = Vec::new();
        for (k, v) in host {
            wire_push(&mut plumbing, k.as_encoded_bytes(), Some(v.as_encoded_bytes()));
        }
        let mut flags: u32 = 0;
        if self.env_clear {
            flags |= 1;
        }
        if self_exec {
            flags |= 2;
        }
        // a package binary this run prepared (a test's CARGO_BIN_EXE_<name>): its host builds as
        // this run did (relax-base progenv.rs, relax issue 168)
        let program = self.program.as_encoded_bytes();
        if unsafe { __relax_prepared_bin(program.as_ptr(), program.len()) } != 0 {
            flags |= 16;
        }
        match dir {
            ChildDir::Same => {}
            ChildDir::Virtual(workspace, vfs) => {
                flags |= 4;
                wire_push(&mut plumbing, b"RELAX_WORKSPACE", Some(workspace.as_encoded_bytes()));
                wire_push(&mut plumbing, b"RELAX_VFS", Some(vfs.as_encoded_bytes()));
            }
            ChildDir::Real => flags |= 8,
        }
        let mut p: *const u8 = core::ptr::null();
        let mut n: usize = 0;
        unsafe { __relax_spawn_env(edits.as_ptr(), edits.len(), plumbing.as_ptr(), plumbing.len(), flags, &mut p, &mut n) };
        let mut s: &[u8] = if p.is_null() { &[] } else { unsafe { core::slice::from_raw_parts(p, n) } };
        let mut out = Vec::new();
        while let Some(colon) = s.iter().position(|&b| b == b':') {
            let mut len: usize = 0;
            for &d in &s[..colon] {
                len = len * 10 + (d - b'0') as usize;
            }
            out.push(cstring(s[colon + 1..colon + 1 + len].to_vec())?);
            s = &s[colon + 1 + len..];
        }
        Ok(out)
    }

    /// Under `makepad run` the program's executable is its own hard link of Relax (Relax
    /// selfexe.rs, the first word of RELAX_SELF_EXEC): spawning it runs this program again
    /// (Relax's command line up to `--`, then the new arguments), whatever they are. A spawn of
    /// the loader by its own name (`$RELAX_LOADER run <package>`, `... test`) is not this path, and
    /// runs as written.
    fn self_exec_args(&self) -> Option<Vec<OsString>> {
        let pre = crate::env::host_var_os("RELAX_SELF_EXEC")?.into_string().ok()?;
        // inside a build script (RELAX_AS_RUSTC): its spawns of this executable are RUSTC
        // questions, answered as written (relax_as_rustc); re-running the script would recurse
        if crate::env::host_var_os("RELAX_AS_RUSTC").is_some() {
            return None;
        }
        let parts: Vec<&str> = pre.split('\u{1f}').collect();
        let exe = crate::path::Path::new(parts[0]);
        let p = crate::fs::canonicalize(crate::path::Path::new(&self.program)).ok()?;
        // the program's own executable runs this program
        if p.as_path() != exe {
            return None;
        }
        let mut out: Vec<OsString> = parts.iter().map(|x| OsString::from(*x)).collect();
        out[0] = self.program.clone();
        for a in self.args.iter().skip(1) {
            out.push(a.clone());
        }
        Some(out)
    }

    /// Every spawn asks the host first (Relax tool.rs), with the child's stdio ends and whether it
    /// is plain (no exec, `pre_exec` closures, user or group). Inside a build script's run the host
    /// answers an option-led question of the script's own `$RUSTC` in this process: its handle.
    /// 0: a process answers (always, outside a script's run). `TOOL_REFUSED`: the spawn is refused
    /// (a confined build script starts no process).
    fn tool_spawn(&self, stdin: &Option<OwnedFd>, stdout: &Option<OwnedFd>, stderr: &Option<OwnedFd>, plain: bool) -> u64 {
        let mut argv: Vec<u8> = Vec::new();
        for a in core::iter::once(&self.program).chain(self.args.iter().skip(1)) {
            let b = a.as_encoded_bytes();
            argv.extend_from_slice(alloc::format!("{}:", b.len()).as_bytes());
            argv.extend_from_slice(b);
        }
        let raw = |fd: &Option<OwnedFd>| fd.as_ref().map_or(-1, |fd| fd.as_raw_fd() as i64);
        unsafe { __relax_tool_spawn(argv.as_ptr(), argv.len(), raw(stdin), raw(stdout), raw(stderr), plain as i32) }
    }

    /// CommandExt::exec: replaces this process (real std sys/process/unix/unix.rs exec:
    /// stdio inherited by default, cwd, process group, SIGPIPE default, then execvp).
    pub(crate) fn exec_replace(&mut self) -> io::Error {
        match self.spawn_with_mode(Stdio(StdioKind::Inherit), true) {
            Err(e) => e,
            Ok(_) => io::const_error!(io::ErrorKind::Other, "exec returned"),
        }
    }

    fn spawn_with(&mut self, default: Stdio) -> io::Result<Child> {
        self.spawn_with_mode(default, false)
    }

    /// A current folder under Relax's VFS (a git repository run) is no folder the OS knows: the
    /// child keeps this process's real folder and gets the virtual one as RELAX_WORKSPACE plus the
    /// mount table (RELAX_VFS), which a Relax program's std and Relax itself serve paths from. A
    /// real current folder clears an inherited virtual one.
    fn spawn_with_mode(&mut self, default: Stdio, exec: bool) -> io::Result<Child> {
        // NDK r28 spawn.h: addchdir_np requires API 34; spawning itself requires API 28.
        // The launcher will provide --cwd; never change the Activity process's cwd or fork it.
        #[cfg(target_os = "android")]
        if self.cwd.is_some() || !self.closures.is_empty() || self.uid.is_some() || self.gid.is_some() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "Android posix_spawn does not support cwd, pre_exec, uid or gid"));
        }
        let Some(dir) = self.cwd.clone() else {
            // the child runs in this program's folder: the one it changed to, if it did
            let here = match crate::fs::vfs::chosen() {
                None => ChildDir::Same,
                Some(None) => ChildDir::Real,
                Some(Some(v)) => ChildDir::Virtual(v.into_os_string(), OsString::from(crate::fs::vfs::mounts())),
            };
            return self.spawn_now(default, exec, &here);
        };
        let r = match crate::fs::vfs::kind(Path::new(&dir)) {
            Some((abs, _)) => {
                self.cwd = None;
                self.spawn_now(default, exec, &ChildDir::Virtual(abs.as_os_str().to_os_string(), OsString::from(crate::fs::vfs::mounts())))
            }
            None => self.spawn_now(default, exec, &ChildDir::Real),
        };
        self.cwd = Some(dir);
        r
    }

    /// A spawn in one order: the stdio, the host's question (`tool_spawn`), then everything that
    /// starts a process (`spawn_process`, out of line: a confined build script never reaches it).
    fn spawn_now(&mut self, default: Stdio, exec: bool, dir: &ChildDir) -> io::Result<Child> {
        let default_piped = match default.0 {
            StdioKind::Piped => true,
            _ => false,
        };
        let (stdin_child, stdin_parent) = setup_stdio(self.stdin.take(), default_piped, true)?;
        let (stdout_child, stdout_parent) = setup_stdio(self.stdout.take(), default_piped, false)?;
        let (stderr_child, stderr_parent) = setup_stdio(self.stderr.take(), default_piped, false)?;
        // a build script's `$RUSTC` question: this process answers it with the child's ends of
        // the stdio (Relax tool.rs), and no process starts; a refused spawn is a program that is
        // not there
        let plain = !exec && self.closures.is_empty() && self.uid.is_none() && self.gid.is_none();
        match self.tool_spawn(&stdin_child, &stdout_child, &stderr_child, plain) {
            0 => {}
            TOOL_REFUSED => return Err(io::Error::from_raw_os_error(sys::os::ENOENT)),
            tool => {
                drop(stdin_child);
                drop(stdout_child);
                drop(stderr_child);
                return Ok(Child {
                    pid: 0,
                    tool: Tool(tool),
                    status: None,
                    stdin: stdin_parent.map(|fd| ChildStdin { fd }),
                    stdout: stdout_parent.map(|fd| ChildStdout { fd }),
                    stderr: stderr_parent.map(|fd| ChildStderr { fd }),
                });
            }
        }
        self.spawn_process(exec, dir, (stdin_child, stdin_parent), (stdout_child, stdout_parent), (stderr_child, stderr_parent))
    }

    #[inline(never)]
    fn spawn_process(&mut self, exec: bool, dir: &ChildDir, stdin: (Option<OwnedFd>, Option<OwnedFd>), stdout: (Option<OwnedFd>, Option<OwnedFd>), stderr: (Option<OwnedFd>, Option<OwnedFd>)) -> io::Result<Child> {
        let ((stdin_child, stdin_parent), (stdout_child, stdout_parent), (stderr_child, stderr_parent)) = (stdin, stdout, stderr);
        let mut self_exec = self.self_exec_args();
        // the program again: what this process compiled goes to the disk cache first, so the new
        // process starts from it (Relax run.rs relax_self_spawn)
        if self_exec.is_some() {
            unsafe { __relax_self_spawn() };
        }
        // replacing this process with the program again (an exec, not a spawn) continues the
        // live session: the `--silent` Relax added for re-runs (it ends live editing) goes
        if let Some(v) = self_exec.as_mut().filter(|_| exec && crate::env::host_var_os("RELAX_SELF_EXEC_SILENT_ADDED").is_some()) {
            if v.get(2).is_some_and(|a| a.as_encoded_bytes() == b"--silent") {
                v.remove(2);
            }
        }
        // ... and its clocks go on from this process's start (relax base clock.rs EXEC_ORIGIN_ENV)
        let mut host: Vec<(OsString, OsString)> = Vec::new();
        if exec && self_exec.is_some() {
            if let Some(t0) = crate::env::host_var_os("RELAX_STARTUP_T0") {
                host.push((OsString::from("RELAX_EXEC_ORIGIN_EPOCH"), t0));
            }
        }
        let prog = match &self_exec {
            Some(v) => cstring(v[0].as_encoded_bytes().to_vec())?,
            None => cstring(self.program.as_encoded_bytes().to_vec())?,
        };
        let mut argv_c = Vec::new();
        for a in self_exec.as_ref().unwrap_or(&self.args) {
            argv_c.push(cstring(a.as_encoded_bytes().to_vec())?);
        }
        let mut argv: Vec<*const c_char> = Vec::new();
        for a in &argv_c {
            argv.push(a.as_ptr());
        }
        argv.push(core::ptr::null());
        let envp_c = self.envp(self_exec.is_some(), dir, &host)?;
        let mut envp: Vec<*const c_char> = Vec::new();
        for e in &envp_c {
            envp.push(e.as_ptr());
        }
        envp.push(core::ptr::null());
        let envp_ptr = envp.as_ptr();
        let cwd = match &self.cwd {
            Some(d) => Some(cstring(d.as_encoded_bytes().to_vec())?),
            None => None,
        };


        #[cfg(not(target_os = "android"))]
        // (posix_spawn cannot change the child's user or group: real std forks for them too)
        if !self.closures.is_empty() || self.uid.is_some() || self.gid.is_some() || self.searches_own_path() || self.apple_relative_with_cwd(prog.as_bytes()) {
            if exec {
                // CommandExt::exec: real std runs the closures in this process before the exec
                for p in self.closures.iter_mut() {
                    unsafe { p.call()? };
                }
            } else {
                // real std: no posix_spawn when there are pre_exec closures or the Command's own
                // PATH finds the program -- fork, set the child up, run the closures, exec; a
                // CLOEXEC pipe carries a failure's errno back
                let pid = unsafe { self.fork_exec(&prog, &argv, envp_ptr, &cwd, &stdin_child, &stdout_child, &stderr_child)? };
                drop(stdin_child);
                drop(stdout_child);
                drop(stderr_child);
                return Ok(Child {
                    pid,
                    tool: Tool(0),
                    status: None,
                    stdin: match stdin_parent {
                        Some(fd) => Some(ChildStdin { fd }),
                        None => None,
                    },
                    stdout: match stdout_parent {
                        Some(fd) => Some(ChildStdout { fd }),
                        None => None,
                    },
                    stderr: match stderr_parent {
                        Some(fd) => Some(ChildStderr { fd }),
                        None => None,
                    },
                });
            }
        }
        if exec {
            // CommandExt::exec is real std's do_exec on every Unix: this process gets the child's
            // stdio, folder and process group and SIGPIPE back to its default, then execvp with the
            // new program's environment in place, whose PATH it searches (exec_path_env); it
            // returns only on failure. (An exec by Darwin's posix_spawn with POSIX_SPAWN_SETEXEC
            // failed EBADF with a `Stdio::null()` or a file for stdio: os_exec.rs a02.)
            unsafe {
                for (fd, to) in [(&stdin_child, 0), (&stdout_child, 1), (&stderr_child, 2)] {
                    if let Some(fd) = fd {
                        if dup2(fd.as_raw_fd(), to) < 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                }
                self.set_ids()?;
                if let Some(c) = &cwd {
                    if chdir(c.as_ptr()) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if let Some(pgroup) = self.pgroup {
                    if setpgid(0, pgroup) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                signal(SIGPIPE, 0);
                let _env = crate::env::env_read_lock();
                exec_path_env(prog.as_ptr(), argv.as_ptr(), envp_ptr);
                return Err(io::Error::last_os_error());
            }
        }
        let mut actions = SpawnFileActions { storage: [0; 32] };
        let mut attr = SpawnAttr { storage: [0; 64] };
        let mut pid: sys::pid_t = 0;
        unsafe {
            posix_spawn_file_actions_init(&mut actions as *mut SpawnFileActions);
            posix_spawnattr_init(&mut attr as *mut SpawnAttr);
            if let Some(fd) = &stdin_child {
                posix_spawn_file_actions_adddup2(&mut actions as *mut SpawnFileActions, fd.as_raw_fd(), 0);
            }
            if let Some(fd) = &stdout_child {
                posix_spawn_file_actions_adddup2(&mut actions as *mut SpawnFileActions, fd.as_raw_fd(), 1);
            }
            if let Some(fd) = &stderr_child {
                posix_spawn_file_actions_adddup2(&mut actions as *mut SpawnFileActions, fd.as_raw_fd(), 2);
            }
            #[cfg(not(target_os = "android"))]
            if let Some(c) = &cwd {
                posix_spawn_file_actions_addchdir_np(&mut actions as *mut SpawnFileActions, c.as_ptr());
            }
            // real std (sys/process/unix/unix.rs posix_spawn): the process group, and SIGPIPE
            // back to its default in the child
            let mut flags: c_short = 0;
            if let Some(pgroup) = self.pgroup {
                flags |= POSIX_SPAWN_SETPGROUP;
                let r = posix_spawnattr_setpgroup(&mut attr as *mut SpawnAttr, pgroup);
                if r != 0 {
                    posix_spawn_file_actions_destroy(&mut actions as *mut SpawnFileActions);
                    posix_spawnattr_destroy(&mut attr as *mut SpawnAttr);
                    return Err(io::Error::from_raw_os_error(r));
                }
            }
            let mut default_set = SigSet { storage: [0; 16] };
            sigemptyset(&mut default_set as *mut SigSet);
            sigaddset(&mut default_set as *mut SigSet, SIGPIPE);
            posix_spawnattr_setsigdefault(&mut attr as *mut SpawnAttr, &default_set as *const SigSet);
            flags |= POSIX_SPAWN_SETSIGDEF;
            posix_spawnattr_setflags(&mut attr as *mut SpawnAttr, flags);
            let r = posix_spawnp(&mut pid as *mut sys::pid_t, prog.as_ptr(), &actions as *const SpawnFileActions, &attr as *const SpawnAttr, argv.as_ptr(), envp_ptr);
            posix_spawn_file_actions_destroy(&mut actions as *mut SpawnFileActions);
            posix_spawnattr_destroy(&mut attr as *mut SpawnAttr);
            if r != 0 {
                return Err(io::Error::from_raw_os_error(r));
            }
        }
        drop(stdin_child);
        drop(stdout_child);
        drop(stderr_child);
        Ok(Child {
            pid,
            tool: Tool(0),
            status: None,
            stdin: match stdin_parent {
                Some(fd) => Some(ChildStdin { fd }),
                None => None,
            },
            stdout: match stdout_parent {
                Some(fd) => Some(ChildStdout { fd }),
                None => None,
            },
            stderr: match stderr_parent {
                Some(fd) => Some(ChildStderr { fd }),
                None => None,
            },
        })
    }
}

impl Command {
    /// fork + exec for commands with pre_exec closures (real std's do_exec order: stdio, cwd,
    /// process group, SIGPIPE default, closures, exec). Returns the child's pid, or the error the
    /// child reported through the CLOEXEC pipe (the child is reaped then).
    #[cfg(not(target_os = "android"))]
    unsafe fn fork_exec(&mut self, prog: &CString, argv: &Vec<*const c_char>, envp: *const *const c_char, cwd: &Option<CString>, stdin_child: &Option<OwnedFd>, stdout_child: &Option<OwnedFd>, stderr_child: &Option<OwnedFd>) -> io::Result<sys::pid_t> {
        // Under the JIT the child must find its code built: it has only this thread, and a
        // compile there would wait for locks other threads of this process held at the fork
        // (POSIX: only async-signal-safe work between fork and exec). The loader builds the
        // child's half and the closures, with what they call, now; its fork marks the child
        // (a stub reached there anyway ends it with the function's name, never a hang).
        // A child that reached code built only now (a vtable's fn) ended before its exec, with
        // none of its effects left: the loader built that code, and the fork goes again.
        let loader = ForkLoader::get();
        if let Some(pre) = loader.precompile {
            // each root bounded on its own (the loader's FORK_PRECOMPILE_MAX)
            let half = Self::fork_child_half as usize;
            pre(&half, 1, false);
            for p in &self.closures {
                let run = p.run as usize;
                pre(&run, 1, false);
            }
        }
        let mut again = 0;
        loop {
            let (err_r, err_w) = anon_pipe()?;
            let pid = match loader.fork_exec {
                Some(f) => f(),
                None => fork(),
            };
            if pid < 0 {
                return Err(io::Error::last_os_error());
            }
            if pid == 0 {
                self.fork_child_half(err_w.as_raw_fd(), prog, argv, envp, cwd, stdin_child, stdout_child, stderr_child);
            }
            drop(err_w);
            let r = self.fork_exec_wait(pid, err_r);
            match loader.fork_exec_done {
                Some(done) if done(pid) != 0 && again < 64 => {
                    let mut status: c_int = 0;
                    while sys::waitpid(pid, &mut status as *mut c_int, 0) < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {}
                    again += 1;
                }
                _ => return r,
            }
        }
    }

    /// The child's half of fork_exec: stdio, cwd, process group, SIGPIPE default, the
    /// closures, exec; a failure's errno goes back through the CLOEXEC pipe `w`.
    #[cfg(not(target_os = "android"))]
    unsafe fn fork_child_half(&mut self, w: c_int, prog: &CString, argv: &Vec<*const c_char>, envp: *const *const c_char, cwd: &Option<CString>, stdin_child: &Option<OwnedFd>, stdout_child: &Option<OwnedFd>, stderr_child: &Option<OwnedFd>) -> ! {
        for (fd, to) in [(stdin_child, 0), (stdout_child, 1), (stderr_child, 2)] {
            if let Some(fd) = fd {
                if sys::dup2(fd.as_raw_fd(), to) < 0 {
                    child_fail(w, io::Error::last_os_error());
                }
            }
        }
        if let Err(e) = self.set_ids() {
            child_fail(w, e);
        }
        if let Some(c) = cwd {
            if sys::chdir(c.as_ptr()) != 0 {
                child_fail(w, io::Error::last_os_error());
            }
        }
        if let Some(pgroup) = self.pgroup {
            if fork_setpgid(0, pgroup) != 0 {
                child_fail(w, io::Error::last_os_error());
            }
        }
        fork_signal(SIGPIPE, 0);
        for p in self.closures.iter_mut() {
            if let Err(e) = p.call() {
                child_fail(w, e);
            }
        }
        exec_path_env(prog.as_ptr(), argv.as_ptr(), envp);
        child_fail(w, io::Error::last_os_error())
    }

    /// The parent's half of fork_exec: the child's pid once it exec'd (the CLOEXEC pipe
    /// closed), or the errno it reported (the child is reaped then).
    #[cfg(not(target_os = "android"))]
    unsafe fn fork_exec_wait(&mut self, pid: sys::pid_t, err_r: OwnedFd) -> io::Result<sys::pid_t> {
        let mut buf = [0u8; 4];
        let mut got = 0usize;
        loop {
            let n = sys::read(err_r.as_raw_fd(), buf.as_mut_ptr().add(got) as *mut c_void, 4 - got);
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                break;
            }
            got += n as usize;
            if got == 4 {
                break;
            }
        }
        if got == 0 {
            return Ok(pid); // exec closed the pipe
        }
        let mut status: c_int = 0;
        while sys::waitpid(pid, &mut status as *mut c_int, 0) < 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        if got == 4 {
            Err(io::Error::from_raw_os_error(i32::from_be_bytes(buf)))
        } else {
            Err(io::const_error!(io::ErrorKind::Other, "short read on the CLOEXEC pipe"))
        }
    }
}

/// A CommandExt::pre_exec closure, with the code that calls it: the child calls it through
/// `run` (built before the fork, with the closure: `__relax_precompile`), not through the box's
/// vtable, whose entries may still be unbuilt.
pub(crate) struct PreExec {
    f: alloc::boxed::Box<dyn FnMut() -> io::Result<()> + Send + Sync>,
    run: unsafe fn(*mut u8) -> io::Result<()>,
}

impl PreExec {
    unsafe fn call(&mut self) -> io::Result<()> {
        (self.run)(&mut *self.f as *mut (dyn FnMut() -> io::Result<()> + Send + Sync) as *mut u8)
    }
}

/// PreExec::run for closures of type F.
pub(crate) unsafe fn run_pre_exec<F: FnMut() -> io::Result<()>>(f: *mut u8) -> io::Result<()> {
    (*(f as *mut F))()
}

/// The loader's fork-for-exec entry points (jit.rs / forkexec.rs), found through dlsym.
/// When the symbols are unavailable, spawning uses plain fork.
#[cfg(not(target_os = "android"))]
struct ForkLoader {
    precompile: Option<unsafe extern "C" fn(*const usize, usize, bool) -> u64>,
    fork_exec: Option<extern "C" fn() -> sys::pid_t>,
    fork_exec_done: Option<extern "C" fn(sys::pid_t) -> u32>,
}

extern "C" {
    /// Relax run.rs relax_self_spawn: the disk cache written before this program spawns or execs
    /// itself again.
    fn __relax_self_spawn();
}

#[cfg(not(target_os = "android"))]
impl ForkLoader {
    fn get() -> ForkLoader {
        unsafe fn sym(name: &core::ffi::CStr) -> usize {
            #[cfg(target_vendor = "apple")]
            const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
            #[cfg(not(target_vendor = "apple"))]
            const RTLD_DEFAULT: *mut c_void = core::ptr::null_mut();
            dlsym(RTLD_DEFAULT, name.as_ptr()) as usize
        }
        unsafe {
            let (p, f, d) = (sym(c"__relax_precompile"), sym(c"__relax_fork_exec"), sym(c"__relax_fork_exec_done"));
            ForkLoader {
                precompile: (p != 0).then(|| core::mem::transmute::<usize, unsafe extern "C" fn(*const usize, usize, bool) -> u64>(p)),
                fork_exec: (f != 0).then(|| core::mem::transmute::<usize, extern "C" fn() -> sys::pid_t>(f)),
                fork_exec_done: (d != 0).then(|| core::mem::transmute::<usize, extern "C" fn(sys::pid_t) -> u32>(d)),
            }
        }
    }
}

/// In a forked child: report `e`'s errno through the CLOEXEC pipe and exit (EINVAL for errors
/// without an OS code, as real std).
unsafe fn child_fail(fd: c_int, e: io::Error) -> ! {
    let code: i32 = match e.raw_os_error() {
        Some(c) => c,
        None => 22,
    };
    let bytes = code.to_be_bytes();
    sys::write(fd, bytes.as_ptr() as *const c_void, 4);
    sys::_exit(1)
}

/// real std's do_exec tail: the new program's environment becomes this process's `environ`,
/// then execvp, whose PATH search reads it, so the Command's own PATH finds a bare program name
/// (glibc's execvpe and posix_spawnp search the caller's). Returns only on failure, with this
/// process's environment back (errno kept: a store sets none).
unsafe fn exec_path_env(file: *const c_char, argv: *const *const c_char, envp: *const *const c_char) {
    let was = sys::os::environ();
    sys::os::set_environ(envp);
    execvp(file, argv);
    sys::os::set_environ(was);
}

/// Where a child runs, for its environment (relax-base progenv.rs ChildDir): this process's folder,
/// a virtual folder of a git run (the folder and the mount table), or a real folder.
enum ChildDir {
    Same,
    Virtual(OsString, OsString),
    Real,
}

/// One entry of the host's wire form (relax-base progenv.rs `encode`): its byte length, `:`,
/// `NAME=value`, or `NAME` alone for a removal.
fn wire_push(out: &mut Vec<u8>, k: &[u8], v: Option<&[u8]>) {
    let n = k.len() + v.map_or(0, |v| v.len() + 1);
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    let mut m = n;
    loop {
        i -= 1;
        digits[i] = b'0' + (m % 10) as u8;
        m /= 10;
        if m == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[i..]);
    out.push(b':');
    out.extend_from_slice(k);
    if let Some(v) = v {
        out.push(b'=');
        out.extend_from_slice(v);
    }
}

/// `__relax_tool_spawn`'s answer for a refused spawn (Relax tool.rs TOOL_REFUSED)
const TOOL_REFUSED: u64 = u64::MAX;

extern "C" {
    fn __relax_spawn_env(edits: *const u8, edits_len: usize, host: *const u8, host_len: usize, flags: u32, out: *mut *const u8, out_len: *mut usize);
    /// relax-base progenv.rs prepared_bin: 1 for a package binary this run prepared
    fn __relax_prepared_bin(path: *const u8, len: usize) -> i32;
    /// Relax tool.rs: a build script's `$RUSTC` question answered by this process (a handle), or 0
    fn __relax_tool_spawn(argv: *const u8, len: usize, stdin: i64, stdout: i64, stderr: i64, plain: i32) -> u64;
    fn __relax_tool_wait(handle: u64, block: i32) -> i64;
    fn __relax_tool_release(handle: u64);
}

/// Iterator over a Command's arguments (Command::get_args).
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct CommandArgs<'a> {
    inner: core::slice::Iter<'a, OsString>,
}

impl<'a> Iterator for CommandArgs<'a> {
    type Item = &'a OsStr;
    fn next(&mut self) -> Option<&'a OsStr> {
        self.inner.next().map(|s| s.as_os_str())
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a> ExactSizeIterator for CommandArgs<'a> {
    fn len(&self) -> usize {
        self.inner.len()
    }
}

impl<'a> fmt::Debug for CommandArgs<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandArgs").field("inner", &self.inner.as_slice()).finish()
    }
}

/// Iterator over a Command's explicitly set / removed variables (Command::get_envs).
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct CommandEnvs<'a> {
    inner: alloc::vec::IntoIter<(&'a OsStr, Option<&'a OsStr>)>,
}

impl<'a> Iterator for CommandEnvs<'a> {
    type Item = (&'a OsStr, Option<&'a OsStr>);
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a> ExactSizeIterator for CommandEnvs<'a> {
    fn len(&self) -> usize {
        self.inner.len()
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut first = true;
        for a in &self.args {
            if !first {
                f.write_str(" ")?;
            }
            first = false;
            fmt::Debug::fmt(a, f)?;
        }
        Ok(())
    }
}

fn cstring(b: Vec<u8>) -> io::Result<CString> {
    match CString::new(b) {
        Ok(c) => Ok(c),
        Err(_) => Err(io::const_error!(io::ErrorKind::InvalidInput, "nul byte found in provided data")),
    }
}

/// (fd for the child, parent end of a pipe)
fn setup_stdio(cfg: Option<Stdio>, default_piped: bool, readable_by_child: bool) -> io::Result<(Option<OwnedFd>, Option<OwnedFd>)> {
    let kind = match cfg {
        Some(s) => s.0,
        None => {
            if default_piped && readable_by_child {
                StdioKind::Null
            } else if default_piped {
                StdioKind::Piped
            } else {
                StdioKind::Inherit
            }
        }
    };
    match kind {
        StdioKind::Inherit => Ok((None, None)),
        StdioKind::Fd(fd) => Ok((Some(fd), None)),
        // (a copy of the descriptor as it is at the spawn; the child's slot gets it)
        StdioKind::Static(fd) => Ok((Some(unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?), None)),
        StdioKind::Null => {
            let mut opts = crate::fs::OpenOptions::new();
            opts.read(readable_by_child).write(!readable_by_child);
            let f = opts.open("/dev/null")?;
            Ok((Some(OwnedFd::from(f)), None))
        }
        StdioKind::Piped => {
            let (r, w) = anon_pipe()?;
            if readable_by_child {
                Ok((Some(r), Some(w)))
            } else {
                Ok((Some(w), Some(r)))
            }
        }
    }
}

/// io::pipe: close-on-exec from the start where the OS can, as real std. Set after the pipe, another
/// thread's fork in between leaves the write end open in its child: a read of this pipe then waits
/// for that child to end (a spawn's error pipe held a devhub test's hub in its spawn, 11-04).
fn anon_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (r, w) = io::pipe()?;
    Ok((r.into(), w.into()))
}

#[repr(C)]
struct SpawnFileActions {
    storage: [u64; 32],
}

#[repr(C)]
struct SpawnAttr {
    storage: [u64; 64],
}

/// sigset_t (4 bytes on Darwin, 128 on Linux glibc): storage for either.
#[repr(C)]
struct SigSet {
    storage: [u64; 16],
}

const POSIX_SPAWN_SETPGROUP: c_short = 0x02;
const POSIX_SPAWN_SETSIGDEF: c_short = 0x04;
const SIGPIPE: c_int = 13;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

const POLLIN: c_short = 1;
const EPERM: i32 = 1;
// setgroups' count: size_t on Linux, int on the BSDs and Darwin
#[cfg(any(target_os = "linux", target_os = "android"))]
type SetgroupsLen = usize;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
type SetgroupsLen = c_int;

extern "C" {
    fn posix_spawnp(pid: *mut sys::pid_t, file: *const c_char, actions: *const SpawnFileActions, attr: *const SpawnAttr, argv: *const *const c_char, envp: *const *const c_char) -> c_int;
    fn posix_spawn_file_actions_init(a: *mut SpawnFileActions) -> c_int;
    fn posix_spawn_file_actions_destroy(a: *mut SpawnFileActions) -> c_int;
    fn posix_spawn_file_actions_adddup2(a: *mut SpawnFileActions, fd: c_int, newfd: c_int) -> c_int;
    #[cfg(not(target_os = "android"))]
    fn posix_spawn_file_actions_addchdir_np(a: *mut SpawnFileActions, path: *const c_char) -> c_int;
    fn posix_spawnattr_init(a: *mut SpawnAttr) -> c_int;
    fn posix_spawnattr_destroy(a: *mut SpawnAttr) -> c_int;
    fn posix_spawnattr_setflags(a: *mut SpawnAttr, flags: c_short) -> c_int;
    fn posix_spawnattr_setpgroup(a: *mut SpawnAttr, pgroup: sys::pid_t) -> c_int;
    fn posix_spawnattr_setsigdefault(a: *mut SpawnAttr, set: *const SigSet) -> c_int;
    fn sigemptyset(set: *mut SigSet) -> c_int;
    fn dup2(fd: c_int, to: c_int) -> c_int;
    fn chdir(path: *const c_char) -> c_int;
    fn setpgid(pid: sys::pid_t, pgid: sys::pid_t) -> c_int;
    fn setuid(uid: sys::uid_t) -> c_int;
    fn setgid(gid: sys::gid_t) -> c_int;
    fn setgroups(len: SetgroupsLen, groups: *const sys::gid_t) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
    fn sigaddset(set: *mut SigSet, sig: c_int) -> c_int;
    #[cfg(not(target_os = "android"))]
    fn fork() -> sys::pid_t;
    #[cfg(not(target_os = "android"))]
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    #[cfg(not(target_os = "android"))]
    #[link_name = "setpgid"]
    fn fork_setpgid(pid: sys::pid_t, pgid: sys::pid_t) -> c_int;
    #[cfg(not(target_os = "android"))]
    #[link_name = "signal"]
    fn fork_signal(sig: c_int, handler: usize) -> usize;
    fn poll(fds: *mut PollFd, n: u32, timeout: c_int) -> c_int;
}

/// Reads both pipes to the end without deadlocking (poll), like real std's read2.
fn read2(out: Option<ChildStdout>, err: Option<ChildStderr>) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let mut out_fd = match &out {
        Some(o) => o.fd.as_raw_fd(),
        None => -1,
    };
    let mut err_fd = match &err {
        Some(e) => e.fd.as_raw_fd(),
        None => -1,
    };
    let mut chunk = [0u8; 8192];
    while out_fd >= 0 || err_fd >= 0 {
        let mut fds = [PollFd { fd: out_fd, events: POLLIN, revents: 0 }, PollFd { fd: err_fd, events: POLLIN, revents: 0 }];
        let r = unsafe { poll(fds.as_mut_ptr(), 2, -1) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.is_interrupted() {
                continue;
            }
            return Err(e);
        }
        let mut k = 0;
        while k < 2 {
            if fds[k].fd >= 0 && fds[k].revents != 0 {
                let n = unsafe { sys::read(fds[k].fd, chunk.as_mut_ptr() as *mut c_void, chunk.len()) };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if !e.is_interrupted() && e.kind() != io::ErrorKind::WouldBlock {
                        return Err(e);
                    }
                } else if n == 0 {
                    if k == 0 {
                        out_fd = -1;
                    } else {
                        err_fd = -1;
                    }
                } else if k == 0 {
                    out_buf.extend_from_slice(&chunk[..n as usize]);
                } else {
                    err_buf.extend_from_slice(&chunk[..n as usize]);
                }
            }
            k += 1;
        }
    }
    drop(out);
    drop(err);
    Ok((out_buf, err_buf))
}

// ---- Child

pub struct Child {
    pid: sys::pid_t,
    /// a build script's `$RUSTC` question this process answers, or none (a process)
    tool: Tool,
    status: Option<ExitStatus>,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

impl Child {
    /// (an answer of this process's: this process's id)
    pub fn id(&self) -> u32 {
        if self.tool.0 != 0 {
            return id();
        }
        self.pid as u32
    }
    pub fn kill(&mut self) -> io::Result<()> {
        // (an answer ends by itself: it reads at most what the script writes to its stdin)
        if self.status.is_some() || self.tool.0 != 0 {
            return Ok(());
        }
        self.kill_process()
    }
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        drop(self.stdin.take());
        if let Some(s) = self.status {
            return Ok(s);
        }
        if self.tool.0 != 0 {
            let s = ExitStatus(((unsafe { __relax_tool_wait(self.tool.0, 1) } as c_int) & 0xff) << 8);
            self.status = Some(s);
            return Ok(s);
        }
        self.wait_process()
    }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(s) = self.status {
            return Ok(Some(s));
        }
        if self.tool.0 != 0 {
            let code = unsafe { __relax_tool_wait(self.tool.0, 0) };
            if code < 0 {
                return Ok(None);
            }
            let s = ExitStatus(((code as c_int) & 0xff) << 8);
            self.status = Some(s);
            return Ok(Some(s));
        }
        self.try_wait_process()
    }
    // A process's half, out of line as `spawn_process` is: a confined build script has only
    // answers (a Child of its `$RUSTC` question), so its code never reaches these.
    #[inline(never)]
    fn kill_process(&mut self) -> io::Result<()> {
        if unsafe { sys::kill(self.pid, sys::SIGKILL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[inline(never)]
    fn wait_process(&mut self) -> io::Result<ExitStatus> {
        let mut status: c_int = 0;
        loop {
            let r = unsafe { sys::waitpid(self.pid, &mut status as *mut c_int, 0) };
            if r >= 0 {
                break;
            }
            let e = io::Error::last_os_error();
            if !e.is_interrupted() {
                return Err(e);
            }
        }
        let s = ExitStatus(status);
        self.status = Some(s);
        Ok(s)
    }
    #[inline(never)]
    fn try_wait_process(&mut self) -> io::Result<Option<ExitStatus>> {
        let mut status: c_int = 0;
        let r = unsafe { sys::waitpid(self.pid, &mut status as *mut c_int, sys::WNOHANG) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        if r == 0 {
            return Ok(None);
        }
        let s = ExitStatus(status);
        self.status = Some(s);
        Ok(Some(s))
    }
    pub fn wait_with_output(mut self) -> io::Result<Output> {
        drop(self.stdin.take());
        let (out, err) = read2(self.stdout.take(), self.stderr.take())?;
        let status = self.wait()?;
        Ok(Output { status, stdout: out, stderr: err })
    }
}

/// A build script's `$RUSTC` question this process answers (Relax tool.rs): its handle, 0 for a
/// process. It goes with the Child.
struct Tool(u64);

impl Drop for Tool {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { __relax_tool_release(self.0) };
        }
    }
}

impl fmt::Debug for Child {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Child")
            .field("stdin", &self.stdin)
            .field("stdout", &self.stdout)
            .field("stderr", &self.stderr)
            .finish_non_exhaustive()
    }
}

pub struct ChildStdin {
    fd: OwnedFd,
}
pub struct ChildStdout {
    fd: OwnedFd,
}
pub struct ChildStderr {
    fd: OwnedFd,
}

fn fd_read(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
    let r = unsafe { sys::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut c_void, buf.len()) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

fn fd_write(fd: &OwnedFd, buf: &[u8]) -> io::Result<usize> {
    let r = unsafe { sys::write(fd.as_raw_fd(), buf.as_ptr() as *const c_void, buf.len()) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

// Writes through a shared reference, as real std's `impl Write for &ChildStdin`: the pipe is a
// descriptor, so `writeln!(&stdin, ..)` needs no `&mut`.
impl Write for &ChildStdin {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        fd_write(&self.fd, buf)
    }
    /// One writev(2) of the buffers, as real std's ChildStdin
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        io::fd_write_vectored(self.fd.as_raw_fd(), bufs)
    }
    fn is_write_vectored(&self) -> bool {
        true
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Write for ChildStdin {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        (&*self).write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        true
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self).flush()
    }
}
impl Read for ChildStdout {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        fd_read(&self.fd, buf)
    }
}
impl Read for ChildStderr {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        fd_read(&self.fd, buf)
    }
}

impl AsRawFd for ChildStdin {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}
impl AsRawFd for ChildStdout {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}
impl AsRawFd for ChildStderr {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}
impl IntoRawFd for ChildStdout {
    fn into_raw_fd(self) -> RawFd {
        self.fd.into_raw_fd()
    }
}
impl IntoRawFd for ChildStdin {
    fn into_raw_fd(self) -> RawFd {
        self.fd.into_raw_fd()
    }
}
impl IntoRawFd for ChildStderr {
    fn into_raw_fd(self) -> RawFd {
        self.fd.into_raw_fd()
    }
}
impl AsFd for ChildStdin {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
impl From<ChildStdin> for OwnedFd {
    fn from(c: ChildStdin) -> OwnedFd {
        c.fd
    }
}
impl From<OwnedFd> for ChildStdin {
    fn from(fd: OwnedFd) -> ChildStdin {
        ChildStdin { fd }
    }
}
impl AsFd for ChildStdout {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
impl From<ChildStdout> for OwnedFd {
    fn from(c: ChildStdout) -> OwnedFd {
        c.fd
    }
}
impl From<OwnedFd> for ChildStdout {
    fn from(fd: OwnedFd) -> ChildStdout {
        ChildStdout { fd }
    }
}
impl AsFd for ChildStderr {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
impl From<ChildStderr> for OwnedFd {
    fn from(c: ChildStderr) -> OwnedFd {
        c.fd
    }
}
impl From<OwnedFd> for ChildStderr {
    fn from(fd: OwnedFd) -> ChildStderr {
        ChildStderr { fd }
    }
}
impl From<ChildStdin> for Stdio {
    fn from(c: ChildStdin) -> Stdio {
        Stdio(StdioKind::Fd(c.fd))
    }
}
impl From<ChildStdout> for Stdio {
    fn from(c: ChildStdout) -> Stdio {
        Stdio(StdioKind::Fd(c.fd))
    }
}
impl From<ChildStderr> for Stdio {
    fn from(c: ChildStderr) -> Stdio {
        Stdio(StdioKind::Fd(c.fd))
    }
}

impl fmt::Debug for ChildStdin {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ChildStdin").finish_non_exhaustive()
    }
}
impl fmt::Debug for ChildStdout {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ChildStdout").finish_non_exhaustive()
    }
}
impl fmt::Debug for ChildStderr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ChildStderr").finish_non_exhaustive()
    }
}

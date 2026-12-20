//! std::process: Command, Child, Stdio, exit/abort/id. The OS half is selected here:
//! process_unix.rs (posix_spawnp / fork+exec) or process_windows.rs (CreateProcessW) or process_web.rs (none); all expose
//! the same public API.

#[cfg(unix)]
#[path = "process_unix.rs"]
mod imp;
#[cfg(windows)]
#[path = "process_windows.rs"]
mod imp;
#[cfg(target_family = "wasm")]
#[path = "process_web.rs"]
mod imp;

pub use imp::*;

use alloc::vec::Vec;
use core::fmt;
use crate::ffi::{OsStr, OsString};
use crate::io::{self, Write};
use crate::path::Path;

pub struct Stdio(imp::StdioKind);

impl fmt::Debug for Stdio {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Stdio").finish_non_exhaustive()
    }
}

impl Stdio {
    pub fn piped() -> Stdio {
        Stdio(imp::StdioKind::piped())
    }
    pub fn inherit() -> Stdio {
        Stdio(imp::StdioKind::inherit())
    }
    pub fn null() -> Stdio {
        Stdio(imp::StdioKind::null())
    }
}

#[cfg(not(target_family = "wasm"))]
#[derive(PartialEq, Eq, Clone, Copy)]
pub struct ExitStatusError(ExitStatus);

#[cfg(not(target_family = "wasm"))]
impl ExitStatusError {
    pub fn code(&self) -> Option<i32> {
        self.0.code()
    }
    pub fn into_status(&self) -> ExitStatus {
        self.0
    }
}

#[cfg(not(target_family = "wasm"))]
impl fmt::Display for ExitStatusError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "process exited unsuccessfully: {}", self.0)
    }
}

#[cfg(not(target_family = "wasm"))]
impl core::error::Error for ExitStatusError {}

#[cfg(windows)]
type ExitCodeInner = u32;
#[cfg(not(windows))]
type ExitCodeInner = u8;

#[derive(PartialEq, Eq, Clone, Copy)]
pub struct ExitCode(ExitCodeInner);

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for ExitCode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("ExitCode").field(&self.0).finish()
    }
}

#[cfg(target_family = "wasm")]
impl fmt::Debug for ExitCode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        struct Platform(u8);
        impl fmt::Debug for Platform {
            fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.debug_tuple("ExitCode").field(&self.0).finish()
            }
        }
        f.debug_tuple("ExitCode").field(&Platform(self.0)).finish()
    }
}

impl ExitCode {
    pub const SUCCESS: ExitCode = ExitCode(0);
    pub const FAILURE: ExitCode = ExitCode(1);
    pub fn exit_process(self) -> ! {
        exit(self.0 as i32)
    }
    #[cfg(windows)]
    pub(crate) fn from_raw_code(raw: u32) -> ExitCode {
        ExitCode(raw)
    }
    #[doc(hidden)]
    pub fn to_i32(self) -> i32 {
        self.0 as i32
    }
}

impl From<u8> for ExitCode {
    fn from(c: u8) -> ExitCode {
        ExitCode(c as ExitCodeInner)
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

impl Command {
    pub fn args<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&mut self, args: I) -> &mut Command {
        for a in args {
            self.arg(a);
        }
        self
    }
    pub fn envs<I: IntoIterator<Item = (K, V)>, K: AsRef<OsStr>, V: AsRef<OsStr>>(&mut self, vars: I) -> &mut Command {
        for (k, v) in vars {
            self.env(k, v);
        }
        self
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
    pub fn get_current_dir(&self) -> Option<&Path> {
        self.cwd.as_ref().map(|d| Path::new(d))
    }
    #[cfg(not(windows))]
    /// The arguments after the program (std: `get_args`).
    pub fn get_args(&self) -> CommandArgs<'_> {
        CommandArgs { inner: self.args[1..].iter() }
    }
    #[cfg(not(target_family = "wasm"))]
    /// The variables set or removed explicitly, in key order (std keeps them in a BTreeMap).
    pub fn get_envs(&self) -> CommandEnvs<'_> {
        let mut v: Vec<(&OsStr, Option<&OsStr>)> = self.env.iter().map(|(k, x)| (k.as_os_str(), x.as_deref())).collect();
        v.sort_by(|a, b| a.0.cmp(b.0));
        CommandEnvs { inner: v.into_iter() }
    }
}

#[cfg(not(windows))]
/// Iterator over a Command's arguments (Command::get_args).
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct CommandArgs<'a> {
    inner: core::slice::Iter<'a, OsString>,
}

#[cfg(not(windows))]
impl<'a> Iterator for CommandArgs<'a> {
    type Item = &'a OsStr;
    fn next(&mut self) -> Option<&'a OsStr> {
        self.inner.next().map(|s| s.as_os_str())
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

#[cfg(not(windows))]
impl<'a> ExactSizeIterator for CommandArgs<'a> {
    fn len(&self) -> usize {
        self.inner.len()
    }
}

#[cfg(not(windows))]
impl<'a> fmt::Debug for CommandArgs<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandArgs").field("inner", &self.inner.as_slice()).finish()
    }
}

#[cfg(not(target_family = "wasm"))]
/// Iterator over a Command's explicitly set / removed variables (Command::get_envs).
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct CommandEnvs<'a> {
    inner: alloc::vec::IntoIter<(&'a OsStr, Option<&'a OsStr>)>,
}

#[cfg(not(target_family = "wasm"))]
impl<'a> Iterator for CommandEnvs<'a> {
    type Item = (&'a OsStr, Option<&'a OsStr>);
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

#[cfg(not(target_family = "wasm"))]
impl<'a> ExactSizeIterator for CommandEnvs<'a> {
    fn len(&self) -> usize {
        self.inner.len()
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

impl Write for ChildStdin {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        (&*self).write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        <&ChildStdin as Write>::is_write_vectored(&&*self)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self).flush()
    }
}

#[cfg(not(target_family = "wasm"))]
/// Where a child runs, for its environment (relax-base progenv.rs ChildDir): this process's folder,
/// a virtual folder of a git run (the folder and the mount table), or a real folder.
pub(super) enum ChildDir {
    Same,
    Virtual(OsString, OsString),
    Real,
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
/// `__relax_tool_spawn`'s answer for a refused spawn (Relax tool.rs TOOL_REFUSED)
pub(super) const TOOL_REFUSED: u64 = u64::MAX;

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
/// One entry of the host's wire form (relax-base progenv.rs `encode`): its byte length, `:`,
/// `NAME=value`, or `NAME` alone for a removal.
pub(super) fn wire_push(out: &mut Vec<u8>, k: &[u8], v: Option<&[u8]>) {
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

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
extern "C" {
    fn __relax_spawn_env(edits: *const u8, edits_len: usize, host: *const u8, host_len: usize, flags: u32, out: *mut *const u8, out_len: *mut usize);
    /// relax-base progenv.rs prepared_bin: 1 for a package binary this run prepared
    fn __relax_prepared_bin(path: *const u8, len: usize) -> i32;
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
pub(super) fn encode_spawn_env_edits(env: &[(OsString, Option<OsString>)]) -> Vec<u8> {
    let mut edits: Vec<u8> = Vec::new();
    for (k, v) in env {
        wire_push(&mut edits, k.as_encoded_bytes(), v.as_ref().map(|v| v.as_encoded_bytes()));
    }
    edits
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
impl Command {
    /// Build the child environment using the host policy, then decode its native representation.
    fn envp(&self, self_exec: bool, dir: &ChildDir, host: &[(OsString, OsString)]) -> io::Result<imp::Envp> {
        let edits = encode_spawn_env_edits(&self.env);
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
        let s: &[u8] = if p.is_null() { &[] } else { unsafe { core::slice::from_raw_parts(p, n) } };
        imp::decode_envp(s)
    }
}

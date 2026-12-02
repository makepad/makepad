//! std::env: environment variables (behind a RwLock like real std), args, directories.

use alloc::string::String;
use alloc::vec::Vec;
use core::error::Error;
use core::ffi::c_char;
use core::fmt;

use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::path::{Path, PathBuf};
use crate::sync::RwLock;
use crate::sys;

static ENV_LOCK: RwLock<()> = RwLock::new(());

/// Held while an exec has the new program's environment in place (real std's env_read_lock):
/// a set_var or remove_var waits for it.
pub(crate) fn env_read_lock() -> crate::sync::RwLockReadGuard<'static, ()> {
    ENV_LOCK.read().unwrap_or_else(crate::sync::PoisonError::into_inner)
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum VarError {
    NotPresent,
    NotUnicode(OsString),
}

impl fmt::Display for VarError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            VarError::NotPresent => f.write_str("environment variable not found"),
            VarError::NotUnicode(s) => write!(f, "environment variable was not valid unicode: {:?}", s),
        }
    }
}

impl Error for VarError {}

fn c_bytes(p: *const c_char) -> Vec<u8> {
    unsafe { core::slice::from_raw_parts(p as *const u8, sys::strlen(p)).to_vec() }
}

extern "C" {
    fn relax_pm_getenv(key: *const u8, len: usize, out: *mut *const u8, out_len: *mut usize) -> i32;
    // the host (relax-base progenv.rs): the program's view of the environment; the host's value of
    // a name std's own plumbing reads
    fn __relax_env_snapshot(out: *mut *const u8, out_len: *mut usize);
    fn __relax_host_getenv(name: *const c_char) -> *const c_char;
}

/// The host's value of `key`: what std's plumbing reads (the self-exec command line, the virtual
/// folder), never the program's own value of that name.
pub(crate) fn host_var_os(key: &str) -> Option<OsString> {
    crate::fs::run_with_cstr(key.as_bytes(), &|key| {
        let v = unsafe { __relax_host_getenv(key.as_ptr()) };
        Ok(if v.is_null() { None } else { Some(OsString::from_bytes_vec(c_bytes(v))) })
    }).ok().flatten()
}

// Build short keys on the stack like real std: no allocation for an absent variable.
pub fn var_os<K: AsRef<OsStr>>(key: K) -> Option<OsString> {
    let kb = key.as_ref().as_encoded_bytes();
    let mut pm_out: *const u8 = core::ptr::null();
    let mut pm_len: usize = 0;
    if unsafe { relax_pm_getenv(kb.as_ptr(), kb.len(), &mut pm_out, &mut pm_len) } == 0 && !pm_out.is_null() {
        let bytes = unsafe { core::slice::from_raw_parts(pm_out, pm_len).to_vec() };
        return Some(OsString::from_bytes_vec(bytes));
    }
    crate::fs::run_with_cstr(kb, &|key| {
        let _guard = ENV_LOCK.read();
        let v = unsafe { sys::getenv(key.as_ptr()) };
        Ok(if v.is_null() { None } else { Some(OsString::from_bytes_vec(c_bytes(v))) })
    }).ok().flatten()
}

pub fn var<K: AsRef<OsStr>>(key: K) -> Result<String, VarError> {
    match var_os(key) {
        Some(s) => match s.into_string() {
            Ok(s) => Ok(s),
            Err(s) => Err(VarError::NotUnicode(s)),
        },
        None => Err(VarError::NotPresent),
    }
}

/// Unsafe as real std's: a call needs no unsafe block before edition 2024 (`deprecated_safe_2024`).
#[rustc_deprecated_safe_2024(audit_that = "the environment access only happens in single-threaded code")]
pub unsafe fn set_var<K: AsRef<OsStr>, V: AsRef<OsStr>>(key: K, value: V) {
    let (key, value) = (key.as_ref(), value.as_ref());
    let r = crate::fs::run_with_cstr(key.as_encoded_bytes(), &|k| {
        crate::fs::run_with_cstr(value.as_encoded_bytes(), &|v| {
            let _guard = ENV_LOCK.write();
            if unsafe { sys::setenv(k.as_ptr(), v.as_ptr(), 1) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        })
    });
    if let Err(e) = r {
        panic!("failed to set environment variable `{:?}` to `{:?}`: {}", key, value, e);
    }
}

/// Unsafe as real std's: a call needs no unsafe block before edition 2024 (`deprecated_safe_2024`).
#[rustc_deprecated_safe_2024(audit_that = "the environment access only happens in single-threaded code")]
pub unsafe fn remove_var<K: AsRef<OsStr>>(key: K) {
    let key = key.as_ref();
    let r = crate::fs::run_with_cstr(key.as_encoded_bytes(), &|k| {
        let _guard = ENV_LOCK.write();
        if unsafe { sys::unsetenv(k.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    });
    if let Err(e) = r {
        panic!("failed to remove environment variable `{:?}`: {}", key, e);
    }
}

pub struct VarsOs {
    inner: alloc::vec::IntoIter<(OsString, OsString)>,
}

pub struct Vars {
    inner: VarsOs,
}

/// The program's view of the environment: under `makepad run` a reserved name the program wrote
/// is its own value, not its host's (relax-base progenv.rs). Entries as `encode` writes them: per
/// entry its byte length, `:`, `NAME=value`.
pub fn vars_os() -> VarsOs {
    // (a set_var outside the reserved names changes `environ` under this lock, as real std's does)
    let _guard = ENV_LOCK.read();
    let mut p: *const u8 = core::ptr::null();
    let mut n: usize = 0;
    unsafe { __relax_env_snapshot(&mut p, &mut n) };
    let mut s: &[u8] = if p.is_null() { &[] } else { unsafe { core::slice::from_raw_parts(p, n) } };
    let mut out = Vec::new();
    while let Some(colon) = s.iter().position(|&b| b == b':') {
        let mut len: usize = 0;
        for &d in &s[..colon] {
            len = len * 10 + (d - b'0') as usize;
        }
        let e = &s[colon + 1..colon + 1 + len];
        // the first '=' after position 0 splits (a leading '=' is part of the key, as real std does)
        let mut i = 1;
        while i < e.len() && e[i] != b'=' {
            i += 1;
        }
        if i < e.len() {
            out.push((OsString::from_bytes_vec(e[..i].to_vec()), OsString::from_bytes_vec(e[i + 1..].to_vec())));
        }
        s = &s[colon + 1 + len..];
    }
    VarsOs { inner: out.into_iter() }
}

pub fn vars() -> Vars {
    Vars { inner: vars_os() }
}

impl Iterator for VarsOs {
    type Item = (OsString, OsString);
    fn next(&mut self) -> Option<(OsString, OsString)> {
        self.inner.next()
    }
}

impl Iterator for Vars {
    type Item = (String, String);
    fn next(&mut self) -> Option<(String, String)> {
        match self.inner.next() {
            Some((a, b)) => Some((a.into_string().unwrap(), b.into_string().unwrap())),
            None => None,
        }
    }
}

impl fmt::Debug for VarsOs {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("VarsOs").finish_non_exhaustive()
    }
}

impl fmt::Debug for Vars {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Vars").finish_non_exhaustive()
    }
}

// ---- args

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct ArgsOs {
    inner: alloc::vec::IntoIter<OsString>,
}

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Args {
    inner: ArgsOs,
}

pub fn args_os() -> ArgsOs {
    let (argc, argv) = sys::os::args();
    let mut out = Vec::with_capacity(argc);
    let mut i = 0;
    while i < argc {
        unsafe {
            let p = *argv.add(i);
            if p.is_null() {
                break;
            }
            out.push(OsString::from_bytes_vec(c_bytes(p)));
        }
        i += 1;
    }
    ArgsOs { inner: out.into_iter() }
}

pub fn args() -> Args {
    Args { inner: args_os() }
}

impl Iterator for ArgsOs {
    type Item = OsString;
    fn next(&mut self) -> Option<OsString> {
        self.inner.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl ExactSizeIterator for ArgsOs {}

impl DoubleEndedIterator for ArgsOs {
    fn next_back(&mut self) -> Option<OsString> {
        self.inner.next_back()
    }
}

impl Iterator for Args {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        match self.inner.next() {
            Some(s) => Some(s.into_string().unwrap()),
            None => None,
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl ExactSizeIterator for Args {}

impl DoubleEndedIterator for Args {
    fn next_back(&mut self) -> Option<String> {
        match self.inner.next_back() {
            Some(s) => Some(s.into_string().unwrap()),
            None => None,
        }
    }
}

impl fmt::Debug for ArgsOs {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ArgsOs").field("args", &self.inner.as_slice()).finish()
    }
}

impl fmt::Debug for Args {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Args").field("args", &self.inner.inner.as_slice()).finish()
    }
}

// ---- directories

pub fn current_dir() -> io::Result<PathBuf> {
    // a git repository run (Relax's VFS): the virtual workspace folder
    if let Some(d) = crate::fs::vfs::cwd() {
        return Ok(d);
    }
    let mut buf: Vec<u8> = Vec::with_capacity(512);
    loop {
        let cap = buf.capacity();
        buf.resize(cap, 0);
        let r = unsafe { sys::getcwd(buf.as_mut_ptr() as *mut c_char, cap) };
        if !r.is_null() {
            let n = unsafe { sys::strlen(buf.as_ptr() as *const c_char) };
            buf.truncate(n);
            return Ok(PathBuf::from(OsString::from_bytes_vec(buf)));
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(sys::os::ERANGE) {
            return Err(e);
        }
        buf.reserve(cap);
    }
}

/// A git run's virtual folder is no folder the OS knows: it becomes the program's current folder
/// in std (fs_vfs.rs `cwd`); a real one is the OS's, and the program is in no virtual one after it.
pub fn set_current_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let target = match crate::fs::vfs::set_cwd(path.as_ref()) {
        Ok(virtual_result) => return virtual_result,
        Err(target) => target,
    };
    crate::fs::run_path_with_cstr(&target, &|c| {
        if unsafe { sys::chdir(c.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })?;
    crate::fs::vfs::chose_real();
    Ok(())
}

/// Under `makepad run`, the program's own executable: Relax's hard link for this run (Relax
/// selfexe.rs), the first word of RELAX_SELF_EXEC. The process itself runs the loader's file.
fn run_exe() -> Option<PathBuf> {
    let pre = host_var_os("RELAX_SELF_EXEC")?;
    let first = pre.as_encoded_bytes().split(|&b| b == 0x1f).next()?;
    (!first.is_empty()).then(|| PathBuf::from(unsafe { OsString::from_encoded_bytes_unchecked(first.to_vec()) }))
}

pub fn current_exe() -> io::Result<PathBuf> {
    if let Some(p) = run_exe() {
        return Ok(p);
    }
    let mut buf = [0u8; 4096];
    match sys::os::executable_path(&mut buf) {
        Some(n) => {
            let p = PathBuf::from(OsString::from_bytes_vec(buf[..n].to_vec()));
            if cfg!(target_vendor = "apple") {
                // real std canonicalizes _NSGetExecutablePath's result on macOS
                crate::fs::canonicalize(&p)
            } else {
                Ok(p)
            }
        }
        None => Err(io::Error::last_os_error()),
    }
}

pub fn temp_dir() -> PathBuf {
    match var_os("TMPDIR") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from("/tmp"),
    }
}

pub fn home_dir() -> Option<PathBuf> {
    match var_os("HOME") {
        Some(p) => Some(PathBuf::from(p)),
        None => None,
    }
}

// ---- PATH-style lists

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct SplitPaths<'a> {
    rest: Option<&'a [u8]>,
}

pub fn split_paths<T: AsRef<OsStr> + ?Sized>(unparsed: &T) -> SplitPaths<'_> {
    SplitPaths { rest: Some(unparsed.as_ref().as_encoded_bytes()) }
}

impl<'a> Iterator for SplitPaths<'a> {
    type Item = PathBuf;
    fn next(&mut self) -> Option<PathBuf> {
        let rest = self.rest?;
        let mut i = 0;
        while i < rest.len() && rest[i] != b':' {
            i += 1;
        }
        let part = &rest[..i];
        self.rest = if i < rest.len() { Some(&rest[i + 1..]) } else { None };
        Some(PathBuf::from(OsString::from_bytes_vec(part.to_vec())))
    }
}

#[derive(Debug)]
pub struct JoinPathsError;

impl fmt::Display for JoinPathsError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "path segment contains separator `{}`", ':')
    }
}

impl Error for JoinPathsError {}

pub fn join_paths<I, T>(paths: I) -> Result<OsString, JoinPathsError>
where
    I: IntoIterator<Item = T>,
    T: AsRef<OsStr>,
{
    let mut out: Vec<u8> = Vec::new();
    let mut first = true;
    for p in paths {
        let b = p.as_ref().as_encoded_bytes();
        if !first {
            out.push(b':');
        }
        first = false;
        for c in b {
            if *c == b':' {
                return Err(JoinPathsError);
            }
        }
        out.extend_from_slice(b);
    }
    Ok(OsString::from_bytes_vec(out))
}

pub mod consts {
    pub const ARCH: &str = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x86_64" };
    pub const FAMILY: &str = "unix";
    pub const OS: &str = if cfg!(target_os = "macos") { "macos" } else if cfg!(target_os = "ios") { "ios" } else if cfg!(target_os = "android") { "android" } else { "linux" };
    pub const DLL_PREFIX: &str = "lib";
    pub const DLL_SUFFIX: &str = if cfg!(target_vendor = "apple") { ".dylib" } else { ".so" };
    pub const DLL_EXTENSION: &str = if cfg!(target_vendor = "apple") { "dylib" } else { "so" };
    pub const EXE_SUFFIX: &str = "";
    pub const EXE_EXTENSION: &str = "";
}


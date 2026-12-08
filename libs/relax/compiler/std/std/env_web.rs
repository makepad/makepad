//! std::env for the web targets (rustc's sys/env/unsupported.rs, sys/args/unsupported.rs and
//! sys/paths/unsupported.rs): no variables, no arguments, no directories. Same public API as
//! env_unix.rs / env_windows.rs.

use core::error::Error;
use core::fmt;
use core::marker::PhantomData;

use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::path::{Path, PathBuf};

/// No variable is ever set.
pub fn var_os<K: AsRef<OsStr>>(_key: K) -> Option<OsString> {
    None
}

/// Unsafe as real std's: a call needs no unsafe block before edition 2024 (`deprecated_safe_2024`).
#[rustc_deprecated_safe_2024(audit_that = "the environment access only happens in single-threaded code")]
pub unsafe fn set_var<K: AsRef<OsStr>, V: AsRef<OsStr>>(key: K, value: V) {
    let (key, value) = (key.as_ref(), value.as_ref());
    let e = io::const_error!(io::ErrorKind::Unsupported, "cannot set env vars on this platform");
    panic!("failed to set environment variable `{:?}` to `{:?}`: {}", key, value, e);
}

/// Unsafe as real std's: a call needs no unsafe block before edition 2024 (`deprecated_safe_2024`).
#[rustc_deprecated_safe_2024(audit_that = "the environment access only happens in single-threaded code")]
pub unsafe fn remove_var<K: AsRef<OsStr>>(key: K) {
    let key = key.as_ref();
    let e = io::const_error!(io::ErrorKind::Unsupported, "cannot unset env vars on this platform");
    panic!("failed to remove environment variable `{:?}`: {}", key, e);
}

pub struct VarsOs {
    pub(super) inner: Env,
}

/// rustc's `Env(!)`: the iterator cannot be made.
pub(super) struct Env(!);

impl fmt::Debug for Env {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
    }
}

pub fn vars_os() -> VarsOs {
    panic!("not supported on this platform")
}

impl Iterator for VarsOs {
    type Item = (OsString, OsString);
    fn next(&mut self) -> Option<(OsString, OsString)> {
        self.inner.0
    }
}

impl fmt::Debug for VarsOs {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("VarsOs").field("inner", &self.inner).finish()
    }
}

// ---- args: none

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct ArgsOs {
    pub(super) inner: SysArgs,
}

/// rustc's sys `Args {}`: empty.
pub(super) struct SysArgs {}

impl fmt::Debug for SysArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().finish()
    }
}

pub fn args_os() -> ArgsOs {
    ArgsOs { inner: SysArgs {} }
}

impl Iterator for ArgsOs {
    type Item = OsString;
    fn next(&mut self) -> Option<OsString> {
        None
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(0))
    }
}

impl ExactSizeIterator for ArgsOs {
    fn len(&self) -> usize {
        0
    }
}

impl DoubleEndedIterator for ArgsOs {
    fn next_back(&mut self) -> Option<OsString> {
        None
    }
}

impl fmt::Debug for ArgsOs {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ArgsOs").field("inner", &self.inner).finish()
    }
}

// ---- directories: none

pub fn current_dir() -> io::Result<PathBuf> {
    Err(io::Error::UNSUPPORTED_PLATFORM)
}

pub fn set_current_dir<P: AsRef<Path>>(_path: P) -> io::Result<()> {
    Err(io::Error::UNSUPPORTED_PLATFORM)
}

pub fn current_exe() -> io::Result<PathBuf> {
    Err(io::Error::UNSUPPORTED_PLATFORM)
}

pub fn temp_dir() -> PathBuf {
    panic!("no filesystem on this platform")
}

pub fn home_dir() -> Option<PathBuf> {
    None
}

// ---- PATH-style lists: unsupported

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct SplitPaths<'a>(!, PhantomData<&'a ()>);

pub fn split_paths<T: AsRef<OsStr> + ?Sized>(_unparsed: &T) -> SplitPaths<'_> {
    panic!("unsupported")
}

impl<'a> Iterator for SplitPaths<'a> {
    type Item = PathBuf;
    fn next(&mut self) -> Option<PathBuf> {
        self.0
    }
}

impl<'a> fmt::Debug for SplitPaths<'a> {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
    }
}

#[derive(Debug)]
pub struct JoinPathsError {
    inner: imp::JoinPathsError,
}

/// rustc's platform `JoinPathsError` (sys/paths/unsupported.rs), the field of the public one.
mod imp {
    #[derive(Debug)]
    pub struct JoinPathsError;
}

impl fmt::Display for JoinPathsError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let _ = &self.inner;
        "not supported on this platform yet".fmt(f)
    }
}

impl Error for JoinPathsError {}

pub fn join_paths<I, T>(_paths: I) -> Result<OsString, JoinPathsError>
where
    I: IntoIterator<Item = T>,
    T: AsRef<OsStr>,
{
    Err(JoinPathsError { inner: imp::JoinPathsError })
}

pub mod consts {
    pub const ARCH: &str = if cfg!(target_arch = "wasm32") { "wasm32" } else { "wasm64" };
    pub const FAMILY: &str = "";
    pub const OS: &str = "";
    pub const DLL_PREFIX: &str = "";
    pub const DLL_SUFFIX: &str = ".wasm";
    pub const DLL_EXTENSION: &str = "wasm";
    pub const EXE_SUFFIX: &str = ".wasm";
    pub const EXE_EXTENSION: &str = "wasm";
}

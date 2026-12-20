//! std::env: environment variables (behind a RwLock like real std), args, directories.

use super::{c_bytes, VarsOs};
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
#[cfg(not(relax_standalone))]
pub(crate) fn env_read_lock() -> crate::sync::RwLockReadGuard<'static, ()> {
    ENV_LOCK.read().unwrap_or_else(crate::sync::PoisonError::into_inner)
}

/// An exec temporarily replaces environ with storage owned by the command.
/// Readers must finish copying its contents before a failed exec drops that storage.
#[cfg(relax_standalone)]
pub(crate) fn env_write_lock() -> crate::sync::RwLockWriteGuard<'static, ()> {
    ENV_LOCK.write().unwrap_or_else(crate::sync::PoisonError::into_inner)
}

#[cfg(not(relax_standalone))]
extern "C" {
    fn relax_pm_getenv(key: *const u8, len: usize, out: *mut *const u8, out_len: *mut usize) -> i32;
    // the host (relax-base progenv.rs): the program's view of the environment; the host's value of
    // a name std's own plumbing reads
    fn __relax_env_snapshot(out: *mut *const u8, out_len: *mut usize);
    fn __relax_host_getenv(name: *const c_char) -> *const c_char;
}

/// The host's value of `key`: what std's plumbing reads (the self-exec command line, the virtual
/// folder), never the program's own value of that name.
#[cfg(not(relax_standalone))]
pub(crate) fn host_var_os(key: &str) -> Option<OsString> {
    crate::fs::run_with_cstr(key.as_bytes(), &|key| {
        let v = unsafe { __relax_host_getenv(key.as_ptr()) };
        Ok(if v.is_null() { None } else { Some(OsString::from_bytes_vec(c_bytes(v))) })
    }).ok().flatten()
}

// Build short keys on the stack like real std: no allocation for an absent variable.
pub fn var_os<K: AsRef<OsStr>>(key: K) -> Option<OsString> {
    let kb = key.as_ref().as_encoded_bytes();
    #[cfg(not(relax_standalone))]
    {
        let mut pm_out: *const u8 = core::ptr::null();
        let mut pm_len: usize = 0;
        if unsafe { relax_pm_getenv(kb.as_ptr(), kb.len(), &mut pm_out, &mut pm_len) } == 0 && !pm_out.is_null() {
            let bytes = unsafe { core::slice::from_raw_parts(pm_out, pm_len).to_vec() };
            return Some(OsString::from_bytes_vec(bytes));
        }
    }
    crate::fs::run_with_cstr(kb, &|key| {
        let _guard = ENV_LOCK.read();
        let v = unsafe { sys::getenv(key.as_ptr()) };
        Ok(if v.is_null() { None } else { Some(OsString::from_bytes_vec(c_bytes(v))) })
    }).ok().flatten()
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

/// The program's view of the environment: under `makepad run` a reserved name the program wrote
/// is its own value, not its host's (relax-base progenv.rs). Entries as `encode` writes them: per
/// entry its byte length, `:`, `NAME=value`.
#[cfg(not(relax_standalone))]
pub fn vars_os() -> VarsOs {
    // (a set_var outside the reserved names changes `environ` under this lock, as real std's does)
    let _guard = ENV_LOCK.read();
    let mut p: *const u8 = core::ptr::null();
    let mut n: usize = 0;
    unsafe { __relax_env_snapshot(&mut p, &mut n) };
    let raw = if p.is_null() { &[] } else { unsafe { core::slice::from_raw_parts(p, n) } };
    super::decode_env_snapshot(raw)
}

/// Visit each native entry under the lock, retaining its original bytes for exec.
/// As in decode_env_snapshot a leading '=' belongs to the key.
#[cfg(relax_standalone)]
pub(crate) fn each_env(mut visit: impl FnMut(&core::ffi::CStr, usize)) {
    let _guard = ENV_LOCK.read();
    let mut p = sys::os::environ();
    // SAFETY: environ is null or a null-terminated array of C strings. The lock
    // keeps the array and strings alive for the duration of each visit.
    unsafe {
        while !p.is_null() && !(*p).is_null() {
            let entry = core::ffi::CStr::from_ptr(*p);
            let bytes = entry.to_bytes();
            let mut i = 1;
            while i < bytes.len() && bytes[i] != b'=' {
                i += 1;
            }
            visit(entry, i.min(bytes.len()));
            p = p.add(1);
        }
    }
}

#[cfg(relax_standalone)]
pub fn vars_os() -> VarsOs {
    let mut out = Vec::new();
    each_env(|entry, i| {
        let bytes = entry.to_bytes();
        if i < bytes.len() {
            out.push((OsString::from_bytes_vec(bytes[..i].to_vec()), OsString::from_bytes_vec(bytes[i + 1..].to_vec())));
        }
    });
    VarsOs { inner: out.into_iter() }
}

// ---- directories

pub(super) fn os_current_dir() -> io::Result<PathBuf> {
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

pub(super) fn os_set_current_dir(target: &Path) -> io::Result<()> {
    crate::fs::run_path_with_cstr(target, &|c| {
        if unsafe { sys::chdir(c.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}

pub(super) fn os_current_exe() -> io::Result<PathBuf> {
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

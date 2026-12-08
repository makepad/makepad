//! std::env for Windows: the process environment through kernel32's wide-string API (no lock:
//! the Win32 environment calls are thread-safe), args as the runtime recorded them, directories
//! and `;`-separated PATH lists. Semantics follow real std's sys/env/windows.rs and
//! sys/paths/windows.rs.

#![allow(non_snake_case)]

use super::VarsOs;
use alloc::vec::Vec;
use core::error::Error;
use core::ffi::{c_char, c_void};
use core::fmt;

use crate::ffi::{OsStr, OsString};
use crate::io;
use crate::os::windows::ffi::OsStringExt;
use crate::path::{Path, PathBuf};
use crate::sys::os::{cvt, fill_utf16_buf, to_wide, BOOL, DWORD, HANDLE};
use crate::sys::os::{GetLastError, GetModuleFileNameW, GetModuleHandleW};

#[link(name = "kernel32")]
extern "system" {
    fn GetEnvironmentVariableW(name: *const u16, buf: *mut u16, n: DWORD) -> DWORD;
    fn SetEnvironmentVariableW(name: *const u16, value: *const u16) -> BOOL;
    fn GetCurrentDirectoryW(n: DWORD, buf: *mut u16) -> DWORD;
    fn SetCurrentDirectoryW(path: *const u16) -> BOOL;
    fn GetTempPathW(n: DWORD, buf: *mut u16) -> DWORD;
    fn GetProcAddress(module: HANDLE, name: *const c_char) -> *mut c_void;
}

#[link(name = "userenv")]
extern "system" {
    fn GetUserProfileDirectoryW(token: HANDLE, dir: *mut u16, size: *mut DWORD) -> BOOL;
}

const ERROR_INSUFFICIENT_BUFFER: DWORD = 122;

fn os2path(s: &[u16]) -> PathBuf {
    PathBuf::from(OsString::from_wide(s))
}

extern "C" {
    fn relax_pm_getenv(key: *const u8, len: usize, out: *mut *const u8, out_len: *mut usize) -> i32;
    // the program's snapshot and std's host-only plumbing (relax-base progenv.rs)
    fn __relax_env_snapshot(out: *mut *const u8, out_len: *mut usize);
    fn __relax_host_getenv_w(name: *const u16, buf: *mut u16, size: u32) -> u32;
}

pub fn var_os<K: AsRef<OsStr>>(key: K) -> Option<OsString> {
    if let Some(ks) = key.as_ref().to_str() {
        let kb = ks.as_bytes();
        let mut pm_out: *const u8 = core::ptr::null();
        let mut pm_len: usize = 0;
        if unsafe { relax_pm_getenv(kb.as_ptr(), kb.len(), &mut pm_out, &mut pm_len) } == 0 && !pm_out.is_null() {
            if let Ok(s) = core::str::from_utf8(unsafe { core::slice::from_raw_parts(pm_out, pm_len) }) {
                return Some(OsString::from(s));
            }
        }
    }
    let k = match to_wide(key.as_ref()) {
        Ok(k) => k,
        Err(_) => return None,
    };
    match fill_utf16_buf(|buf, n| unsafe { GetEnvironmentVariableW(k.as_ptr(), buf, n) }) {
        Ok(v) => Some(OsString::from_wide(&v)),
        Err(_) => None,
    }
}

/// The host's value of `key`, for std's plumbing, apart from the program's own values.
pub(crate) fn host_var_os(key: &str) -> Option<OsString> {
    let k = to_wide(OsStr::new(key)).ok()?;
    let v = fill_utf16_buf(|buf, n| unsafe { __relax_host_getenv_w(k.as_ptr(), buf, n) }).ok()?;
    Some(OsString::from_wide(&v))
}

/// Unsafe as real std's: a call needs no unsafe block before edition 2024 (`deprecated_safe_2024`).
#[rustc_deprecated_safe_2024(audit_that = "the environment access only happens in single-threaded code")]
pub unsafe fn set_var<K: AsRef<OsStr>, V: AsRef<OsStr>>(key: K, value: V) {
    let (key, value) = (key.as_ref(), value.as_ref());
    let r = match (to_wide(key), to_wide(value)) {
        (Ok(k), Ok(v)) => match cvt(unsafe { SetEnvironmentVariableW(k.as_ptr(), v.as_ptr()) }) {
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        },
        (Err(e), _) => Err(e),
        (_, Err(e)) => Err(e),
    };
    if let Err(e) = r {
        panic!("failed to set environment variable `{:?}` to `{:?}`: {}", key, value, e);
    }
}

/// Unsafe as real std's: a call needs no unsafe block before edition 2024 (`deprecated_safe_2024`).
#[rustc_deprecated_safe_2024(audit_that = "the environment access only happens in single-threaded code")]
pub unsafe fn remove_var<K: AsRef<OsStr>>(key: K) {
    let key = key.as_ref();
    let r = match to_wide(key) {
        Ok(k) => match cvt(unsafe { SetEnvironmentVariableW(k.as_ptr(), core::ptr::null()) }) {
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };
    if let Err(e) = r {
        panic!("failed to remove environment variable `{:?}`: {}", key, e);
    }
}

/// The program's snapshot (relax-base progenv.rs): byte length, `:`, `NAME=value`, as WTF-8.
pub fn vars_os() -> VarsOs {
    let mut p: *const u8 = core::ptr::null();
    let mut n: usize = 0;
    unsafe { __relax_env_snapshot(&mut p, &mut n) };
    let raw = if p.is_null() { &[] } else { unsafe { core::slice::from_raw_parts(p, n) } };
    super::decode_env_snapshot(raw)
}

// ---- directories

pub(super) fn os_current_dir() -> io::Result<PathBuf> {
    let w = fill_utf16_buf(|buf, n| unsafe { GetCurrentDirectoryW(n, buf) })?;
    Ok(os2path(&w))
}

pub(super) fn os_set_current_dir(target: &Path) -> io::Result<()> {
    let w = to_wide(target.as_os_str())?;
    cvt(unsafe { SetCurrentDirectoryW(w.as_ptr()) })?;
    Ok(())
}

pub(super) fn os_current_exe() -> io::Result<PathBuf> {
    let w = fill_utf16_buf(|buf, n| unsafe { GetModuleFileNameW(core::ptr::null_mut(), buf, n) })?;
    Ok(os2path(&w))
}

/// GetTempPath2W (Windows 11 / Server 2022: a per-user directory also for SYSTEM processes),
/// GetTempPathW where kernel32 lacks it (real std's compat fallback).
pub fn temp_dir() -> PathBuf {
    let kernel32: [u16; 13] = [b'k' as u16, b'e' as u16, b'r' as u16, b'n' as u16, b'e' as u16, b'l' as u16, b'3' as u16, b'2' as u16, b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0];
    let name = b"GetTempPath2W\0";
    let f = unsafe {
        let m = GetModuleHandleW(kernel32.as_ptr());
        if m.is_null() {
            core::ptr::null_mut()
        } else {
            GetProcAddress(m, name.as_ptr() as *const c_char)
        }
    };
    let w = if f.is_null() {
        fill_utf16_buf(|buf, n| unsafe { GetTempPathW(n, buf) })
    } else {
        let get: unsafe extern "system" fn(DWORD, *mut u16) -> DWORD = unsafe { core::mem::transmute(f) };
        fill_utf16_buf(|buf, n| unsafe { get(n, buf) })
    };
    os2path(&w.unwrap())
}

/// The profile directory of the process token (GetUserProfileDirectoryW speaks its own buffer
/// protocol: the size includes the NUL).
fn home_dir_crt() -> Option<PathBuf> {
    const CURRENT_PROCESS_TOKEN: isize = -4;
    let r = fill_utf16_buf(|buf, n| {
        let mut sz = n;
        if unsafe { GetUserProfileDirectoryW(CURRENT_PROCESS_TOKEN as HANDLE, buf, &mut sz) } == 0 {
            if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
                0
            } else {
                sz
            }
        } else {
            sz - 1
        }
    });
    match r {
        Ok(w) => Some(os2path(&w)),
        Err(_) => None,
    }
}

/// USERPROFILE when set and non-empty, else the token's profile directory (real std).
pub fn home_dir() -> Option<PathBuf> {
    match var_os("USERPROFILE") {
        Some(p) => {
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
        None => {}
    }
    home_dir_crt()
}

// ---- PATH-style lists: `;`-separated, a `"..."` region may hold `;` (the quotes are dropped)

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct SplitPaths<'a> {
    rest: &'a [u8],
    must_yield: bool,
}

pub fn split_paths<T: AsRef<OsStr> + ?Sized>(unparsed: &T) -> SplitPaths<'_> {
    SplitPaths { rest: unparsed.as_ref().as_encoded_bytes(), must_yield: true }
}

impl<'a> Iterator for SplitPaths<'a> {
    type Item = PathBuf;
    fn next(&mut self) -> Option<PathBuf> {
        let must_yield = self.must_yield;
        self.must_yield = false;
        let mut part: Vec<u8> = Vec::new();
        let mut in_quote = false;
        let rest = self.rest;
        let mut i = 0;
        while i < rest.len() {
            let b = rest[i];
            i += 1;
            if b == b'"' {
                in_quote = !in_quote;
            } else if b == b';' && !in_quote {
                self.must_yield = true;
                break;
            } else {
                part.push(b);
            }
        }
        self.rest = &rest[i..];
        if !must_yield && part.is_empty() {
            None
        } else {
            Some(PathBuf::from(OsString::from_bytes_vec(part)))
        }
    }
}

#[derive(Debug)]
pub struct JoinPathsError;

impl fmt::Display for JoinPathsError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("path segment contains `\"`")
    }
}

impl Error for JoinPathsError {}

/// Joins with `;`; a path holding `;` is quoted, one holding `"` is an error (real std).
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
            out.push(b';');
        }
        first = false;
        let mut has_sep = false;
        for c in b {
            if *c == b'"' {
                return Err(JoinPathsError);
            }
            if *c == b';' {
                has_sep = true;
            }
        }
        if has_sep {
            out.push(b'"');
            out.extend_from_slice(b);
            out.push(b'"');
        } else {
            out.extend_from_slice(b);
        }
    }
    Ok(OsString::from_bytes_vec(out))
}

pub mod consts {
    pub const ARCH: &str = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x86_64" };
    pub const FAMILY: &str = "windows";
    pub const OS: &str = "windows";
    pub const DLL_PREFIX: &str = "";
    pub const DLL_SUFFIX: &str = ".dll";
    pub const DLL_EXTENSION: &str = "dll";
    pub const EXE_SUFFIX: &str = ".exe";
    pub const EXE_EXTENSION: &str = "exe";
}

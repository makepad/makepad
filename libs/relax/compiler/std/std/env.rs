//! std::env: environment variables, args, directories, PATH-style lists and consts. The OS half
//! is selected here: env_unix.rs, env_windows.rs or env_web.rs; all expose the same public API.

#[cfg(unix)]
#[path = "env_unix.rs"]
mod imp;
#[cfg(windows)]
#[path = "env_windows.rs"]
mod imp;
#[cfg(target_family = "wasm")]
#[path = "env_web.rs"]
mod imp;

pub use imp::*;
#[cfg(all(unix, not(relax_standalone)))]
pub(crate) use imp::env_read_lock;
#[cfg(all(unix, relax_standalone))]
pub(crate) use imp::{each_env, env_write_lock};
#[cfg(any(all(unix, not(relax_standalone)), windows))]
pub(crate) use imp::host_var_os;

use alloc::string::String;
use core::error::Error;
use core::fmt;
use crate::ffi::{OsStr, OsString};
#[cfg(not(target_family = "wasm"))]
use alloc::vec::Vec;
#[cfg(not(target_family = "wasm"))]
use core::ffi::c_char;
#[cfg(not(target_family = "wasm"))]
use crate::io;
#[cfg(not(target_family = "wasm"))]
use crate::path::{Path, PathBuf};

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

pub fn var<K: AsRef<OsStr>>(key: K) -> Result<String, VarError> {
    match var_os(key) {
        Some(s) => match s.into_string() {
            Ok(s) => Ok(s),
            Err(s) => Err(VarError::NotUnicode(s)),
        },
        None => Err(VarError::NotPresent),
    }
}

pub struct Vars {
    inner: VarsOs,
}

pub fn vars() -> Vars {
    Vars { inner: vars_os() }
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

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for Vars {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Vars").finish_non_exhaustive()
    }
}

#[cfg(target_family = "wasm")]
impl fmt::Debug for Vars {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Vars").field("inner", &self.inner.inner).finish()
    }
}

#[cfg(not(target_family = "wasm"))]
pub struct VarsOs {
    inner: alloc::vec::IntoIter<(OsString, OsString)>,
}

#[cfg(not(target_family = "wasm"))]
impl Iterator for VarsOs {
    type Item = (OsString, OsString);
    fn next(&mut self) -> Option<(OsString, OsString)> {
        self.inner.next()
    }
}

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for VarsOs {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("VarsOs").finish_non_exhaustive()
    }
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
pub(super) fn decode_env_snapshot(mut s: &[u8]) -> VarsOs {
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

#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Args {
    inner: ArgsOs,
}

pub fn args() -> Args {
    Args { inner: args_os() }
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

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for Args {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Args").field("args", &self.inner.inner.as_slice()).finish()
    }
}

#[cfg(target_family = "wasm")]
impl fmt::Debug for Args {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Args").field("inner", &self.inner.inner).finish()
    }
}

#[cfg(not(target_family = "wasm"))]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct ArgsOs {
    inner: alloc::vec::IntoIter<OsString>,
}

#[cfg(not(target_family = "wasm"))]
pub fn args_os() -> ArgsOs {
    let (argc, argv) = crate::sys::os::args();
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

#[cfg(not(target_family = "wasm"))]
impl Iterator for ArgsOs {
    type Item = OsString;
    fn next(&mut self) -> Option<OsString> {
        self.inner.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

#[cfg(not(target_family = "wasm"))]
impl ExactSizeIterator for ArgsOs {}

#[cfg(not(target_family = "wasm"))]
impl DoubleEndedIterator for ArgsOs {
    fn next_back(&mut self) -> Option<OsString> {
        self.inner.next_back()
    }
}

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for ArgsOs {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ArgsOs").field("args", &self.inner.as_slice()).finish()
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn c_bytes(p: *const c_char) -> Vec<u8> {
    let mut n = 0;
    unsafe {
        while *p.add(n) != 0 {
            n += 1;
        }
        core::slice::from_raw_parts(p as *const u8, n).to_vec()
    }
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
/// Under `makepad run`, the program's own executable: Relax's hard link for this run (Relax
/// selfexe.rs), the first word of RELAX_SELF_EXEC. The process itself runs the loader's file.
fn run_exe() -> Option<PathBuf> {
    let pre = host_var_os("RELAX_SELF_EXEC")?;
    let first = pre.as_encoded_bytes().split(|&b| b == 0x1f).next()?;
    (!first.is_empty()).then(|| PathBuf::from(unsafe { OsString::from_encoded_bytes_unchecked(first.to_vec()) }))
}

#[cfg(not(target_family = "wasm"))]
pub fn current_dir() -> io::Result<PathBuf> {
    // a git repository run (Relax's VFS): the virtual workspace folder
    #[cfg(not(relax_standalone))]
    if let Some(d) = crate::fs::vfs::cwd() {
        return Ok(d);
    }
    imp::os_current_dir()
}

#[cfg(relax_standalone)]
pub fn set_current_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    imp::os_set_current_dir(path.as_ref())
}

#[cfg(not(any(target_family = "wasm", relax_standalone)))]
/// A git run's virtual folder is no folder the OS knows: it becomes the program's current folder
/// in std (fs_vfs.rs `cwd`); a real one is the OS's, and the program is in no virtual one after it.
pub fn set_current_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let target = match crate::fs::vfs::set_cwd(path.as_ref()) {
        Ok(virtual_result) => return virtual_result,
        Err(target) => target,
    };
    imp::os_set_current_dir(&target)?;
    crate::fs::vfs::chose_real();
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
pub fn current_exe() -> io::Result<PathBuf> {
    #[cfg(not(relax_standalone))]
    if let Some(p) = run_exe() {
        return Ok(p);
    }
    imp::os_current_exe()
}

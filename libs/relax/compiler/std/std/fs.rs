//! std::fs: files, metadata, directories. The OS half is selected here: fs_unix.rs (libSystem /
//! glibc calls) or fs_windows.rs (kernel32 handle calls) or fs_web.rs (none); all expose the same public API.

#[cfg(unix)]
#[path = "fs_unix.rs"]
mod imp;
#[cfg(windows)]
#[path = "fs_windows.rs"]
mod imp;
#[cfg(target_family = "wasm")]
#[path = "fs_web.rs"]
mod imp;

pub use imp::*;
// Relax's VFS (git runs): the unix and windows halves of fs, env and process use it
#[cfg(not(any(target_family = "wasm", relax_standalone)))]
#[path = "fs_vfs.rs"]
pub(crate) mod vfs;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use crate::io::{self, Read, Seek, SeekFrom, Write};
use crate::path::Path;
use crate::time::SystemTime;

#[derive(Debug)]
pub enum TryLockError {
    Error(io::Error),
    WouldBlock,
}

impl fmt::Display for TryLockError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            TryLockError::Error(_) => f.pad("lock acquisition failed due to I/O error"),
            TryLockError::WouldBlock => f.pad("lock acquisition failed because the operation would block"),
        }
    }
}

impl core::error::Error for TryLockError {}

impl From<TryLockError> for io::Error {
    fn from(err: TryLockError) -> io::Error {
        match err {
            TryLockError::Error(e) => e,
            TryLockError::WouldBlock => io::ErrorKind::WouldBlock.into(),
        }
    }
}

impl Default for OpenOptions {
    fn default() -> OpenOptions {
        OpenOptions::new()
    }
}

#[cfg(not(target_family = "wasm"))]
impl OpenOptions {
    pub fn read(&mut self, read: bool) -> &mut OpenOptions {
        self.read = read;
        self
    }
    pub fn write(&mut self, write: bool) -> &mut OpenOptions {
        self.write = write;
        self
    }
    pub fn append(&mut self, append: bool) -> &mut OpenOptions {
        self.append = append;
        self
    }
    pub fn truncate(&mut self, truncate: bool) -> &mut OpenOptions {
        self.truncate = truncate;
        self
    }
    pub fn create(&mut self, create: bool) -> &mut OpenOptions {
        self.create = create;
        self
    }
    pub fn create_new(&mut self, create_new: bool) -> &mut OpenOptions {
        self.create_new = create_new;
        self
    }
}

#[cfg(not(target_family = "wasm"))]
fn needs_write() -> io::Error {
    io::Error::from_string(io::ErrorKind::InvalidInput, String::from("creating or truncating a file requires write or append access"))
}

impl File {
    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new().read(true).open(path.as_ref())
    }
    pub fn create<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new().write(true).create(true).truncate(true).open(path.as_ref())
    }
    pub fn create_new<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).create_new(true).open(path.as_ref())
    }
    pub fn options() -> OpenOptions {
        OpenOptions::new()
    }
    pub fn sync_data(&self) -> io::Result<()> {
        self.sync_all()
    }
    pub fn set_modified(&self, time: SystemTime) -> io::Result<()> {
        self.set_times(FileTimes::new().set_modified(time))
    }
}

impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buf)
    }
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        (&*self).read_to_end(buf)
    }
}

#[cfg(not(target_family = "wasm"))]
fn read_to_end(mut file: &File, buf: &mut Vec<u8>, size_hint: Option<usize>) -> io::Result<usize> {
    if let Some(n) = size_hint {
        buf.reserve(n);
    }
    let start = buf.len();
    let mut chunk = [0u8; 8 * 1024];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return Ok(buf.len() - start),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => {
                if !e.is_interrupted() {
                    return Err(e);
                }
            }
        }
    }
}

impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        (&*self).write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        <&File as Write>::is_write_vectored(&&*self)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self).flush()
    }
}

impl Seek for File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        (&*self).seek(pos)
    }
}

#[cfg(not(target_family = "wasm"))]
/// Times to set on a file (File::set_times).
#[derive(Copy, Clone, Debug, Default)]
pub struct FileTimes {
    pub(super) accessed: Option<SystemTime>,
    pub(super) modified: Option<SystemTime>,
    #[cfg(any(windows, target_vendor = "apple"))]
    pub(crate) created: Option<SystemTime>,
}

#[cfg(not(target_family = "wasm"))]
impl FileTimes {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_accessed(mut self, t: SystemTime) -> Self {
        self.accessed = Some(t);
        self
    }
    pub fn set_modified(mut self, t: SystemTime) -> Self {
        self.modified = Some(t);
        self
    }
    #[cfg(windows)]
    pub(crate) fn with_created(mut self, t: SystemTime) -> Self {
        self.created = Some(t);
        self
    }
}

#[cfg(not(target_family = "wasm"))]
impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.file_type().is_dir()
    }
    pub fn is_file(&self) -> bool {
        self.file_type().is_file()
    }
    pub fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }
}

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Metadata")
            .field("file_type", &self.file_type())
            .field("permissions", &self.permissions())
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for FileType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("FileType")
            .field("is_file", &self.is_file())
            .field("is_dir", &self.is_dir())
            .field("is_symlink", &self.is_symlink())
            .finish_non_exhaustive()
    }
}

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for ReadDir {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("ReadDir").field(&*self.root).finish()
    }
}

#[cfg(not(target_family = "wasm"))]
impl fmt::Debug for DirEntry {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("DirEntry").field(&self.path()).finish()
    }
}

impl Default for DirBuilder {
    fn default() -> DirBuilder {
        DirBuilder::new()
    }
}

impl DirBuilder {
    pub fn recursive(&mut self, recursive: bool) -> &mut DirBuilder {
        self.recursive = recursive;
        self
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn create_dir_all_with(path: &Path, mkdir: &dyn Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    if path == Path::new("") {
        return Ok(());
    }
    match mkdir(path) {
        Ok(()) => return Ok(()),
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                if path.is_dir() {
                    return Ok(());
                }
                return Err(e);
            }
        }
    }
    match path.parent() {
        Some(p) => create_dir_all_with(p, mkdir)?,
        None => return Err(io::const_error!(io::ErrorKind::Uncategorized, "failed to create whole tree")),
    }
    match mkdir(path) {
        Ok(()) => Ok(()),
        Err(e) => {
            if path.is_dir() {
                Ok(())
            } else {
                Err(e)
            }
        }
    }
}

pub fn read<P: AsRef<Path>>(path: P) -> io::Result<Vec<u8>> {
    #[cfg(not(any(target_family = "wasm", relax_standalone)))]
    if let Some((abs, vfs::Kind::File(_))) = vfs::kind(path.as_ref()) {
        vfs::note(&abs, b'f');
        return vfs::read(&*abs);
    }
    let mut file = File::open(path.as_ref())?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {
    #[cfg(not(any(target_family = "wasm", relax_standalone)))]
    if let Some((abs, vfs::Kind::File(_))) = vfs::kind(path.as_ref()) {
        vfs::note(&abs, b'f');
        return String::from_utf8(vfs::read(&*abs)?).map_err(|_| io::Error::INVALID_UTF8);
    }
    let mut file = File::open(path.as_ref())?;
    let mut s = String::new();
    file.read_to_string(&mut s)?;
    Ok(s)
}

pub fn write<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> io::Result<()> {
    File::create(path.as_ref())?.write_all(contents.as_ref())
}

/// In a virtual folder: in the edits folder ([`DirBuilder::create`]).
pub fn create_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    #[cfg(not(target_family = "wasm"))]
    {
        DirBuilder::new().create(path.as_ref())
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = path;
        Err(io::Error::UNSUPPORTED_PLATFORM)
    }
}

pub fn create_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    DirBuilder::new().recursive(true).create(path.as_ref())
}

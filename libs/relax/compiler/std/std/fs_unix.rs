//! std::fs for unix (libSystem / glibc calls through crate::sys).

use alloc::ffi::CString;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void, CStr};
use core::fmt;
use core::mem::MaybeUninit;

use crate::ffi::{OsStr, OsString};
use crate::io::{self, Read, Seek, SeekFrom, Write};
use crate::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use crate::path::{Path, PathBuf};
use crate::sys;
use crate::sys::os::stat_t;
use crate::time::SystemTime;

// ---- Relax's VFS (fs_vfs.rs): a git run's files come from the repository's store.

use super::vfs;

/// The stat of a virtual entry (a regular file of its size and time, or a folder).
pub(crate) fn vfs_stat(k: &vfs::Kind) -> stat_t {
    match k {
        vfs::Kind::File(s) => stat_t::synthetic(sys::S_IFREG | 0o644, s.len as i64, s.mtime_ns),
        _ => stat_t::synthetic(sys::S_IFDIR | 0o755, 0, 0),
    }
}

// Keep the stack buffer below the size that needs a probe frame (real std).
const MAX_STACK_ALLOCATION: usize = 384;
const NUL_ERR: io::Error = io::const_error!(io::ErrorKind::InvalidInput, "file name contained an unexpected NUL byte");

#[inline]
pub(crate) fn run_path_with_cstr<T>(path: &Path, f: &dyn Fn(&CStr) -> io::Result<T>) -> io::Result<T> {
    run_with_cstr(path.as_os_str().as_encoded_bytes(), f)
}

#[inline]
pub(crate) fn run_with_cstr<T>(bytes: &[u8], f: &dyn Fn(&CStr) -> io::Result<T>) -> io::Result<T> {
    // Erase the closure type so each caller does not duplicate the conversion.
    if bytes.len() >= MAX_STACK_ALLOCATION {
        run_with_cstr_allocating(bytes, f)
    } else {
        unsafe { run_with_cstr_stack(bytes, f) }
    }
}

/// # Safety
/// `bytes` must be shorter than `MAX_STACK_ALLOCATION` to leave room for the NUL.
unsafe fn run_with_cstr_stack<T>(bytes: &[u8], f: &dyn Fn(&CStr) -> io::Result<T>) -> io::Result<T> {
    let mut buf = MaybeUninit::<[u8; MAX_STACK_ALLOCATION]>::uninit();
    let buf_ptr = buf.as_mut_ptr() as *mut u8;
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), buf_ptr, bytes.len());
        buf_ptr.add(bytes.len()).write(0);
    }
    match CStr::from_bytes_with_nul(unsafe { core::slice::from_raw_parts(buf_ptr, bytes.len() + 1) }) {
        Ok(c) => f(c),
        Err(_) => Err(NUL_ERR),
    }
}

#[cold]
#[inline(never)]
fn run_with_cstr_allocating<T>(bytes: &[u8], f: &dyn Fn(&CStr) -> io::Result<T>) -> io::Result<T> {
    match CString::new(bytes) {
        Ok(c) => f(&c),
        Err(_) => Err(NUL_ERR),
    }
}

fn cvt(r: c_int) -> io::Result<c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

fn cvt_r<F: FnMut() -> c_int>(mut f: F) -> io::Result<c_int> {
    loop {
        let r = f();
        if r >= 0 {
            return Ok(r);
        }
        let e = io::Error::last_os_error();
        if !e.is_interrupted() {
            return Err(e);
        }
    }
}

fn needs_write() -> io::Error {
    io::Error::from_string(io::ErrorKind::InvalidInput, String::from("creating or truncating a file requires write or append access"))
}

// ---- File

pub struct File {
    fd: OwnedFd,
    /// A virtual file's stat (its bytes are a private copy in `fd`).
    virtual_stat: Option<vfs::Stat>,
}

extern "C" {
    /// An anonymous file of this process, close-on-exec, made by the host (compiler jit.rs
    /// `relax_anon_fd`; a confined build script's broker makes it there): -1 and errno on failure.
    fn __relax_anon_fd() -> c_int;
}

/// A virtual file's private copy: an anonymous file, which names nothing on any disk.
fn virtual_fd() -> io::Result<OwnedFd> {
    let fd = cvt_r(|| unsafe { __relax_anon_fd() })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A folder fd that names no folder: a fresh empty folder in the temp folder, removed once it is
/// open (the fd stays a folder's: fstat and fsync work on it, reads fail EISDIR).
fn virtual_dir_fd() -> io::Result<OwnedFd> {
    static NEXT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let pid = unsafe { sys::getpid() };
    loop {
        let n = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let path = crate::env::temp_dir().join(alloc::format!("relax-vfs-dir-{pid}-{n}"));
        let c = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| NUL_ERR)?;
        if let Err(e) = cvt(unsafe { sys::mkdir(c.as_ptr(), 0o700) }) {
            // a folder left by an earlier process of the same pid: the next name
            if e.kind() == io::ErrorKind::AlreadyExists { continue; }
            return Err(e);
        }
        let fd = cvt_r(|| unsafe { sys::open(c.as_ptr(), sys::O_RDONLY | sys::os::O_DIRECTORY | sys::os::O_CLOEXEC, 0 as core::ffi::c_uint) });
        unsafe { sys::rmdir(c.as_ptr()) };
        return Ok(unsafe { OwnedFd::from_raw_fd(fd?) });
    }
}

#[derive(Clone, Debug)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
    custom_flags: i32,
    mode: u32,
}

impl OpenOptions {
    pub fn new() -> OpenOptions {
        OpenOptions { read: false, write: false, append: false, truncate: false, create: false, create_new: false, custom_flags: 0, mode: 0o666 }
    }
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
    pub(crate) fn set_mode(&mut self, mode: u32) {
        self.mode = mode;
    }
    pub(crate) fn set_custom_flags(&mut self, flags: i32) {
        self.custom_flags = flags;
    }
    pub fn open<P: AsRef<Path>>(&self, path: P) -> io::Result<File> {
        if let Some((abs, k)) = vfs::kind(path.as_ref()) {
            if self.write || self.append || self.truncate || self.create || self.create_new {
                // the run's edits folder, if it has one (else read-only)
                let how = if self.truncate || (self.create_new && matches!(k, vfs::Kind::Missing)) || (!self.append && matches!(k, vfs::Kind::Missing)) { vfs::Edit::Replace } else { vfs::Edit::Keep };
                let disk = vfs::edit_target(&*abs, how).unwrap_or_else(|| Err(vfs::read_only()))?;
                return run_path_with_cstr(&disk, &|c| self.open_c(c));
            }
            vfs::note(&abs, b'f');
            return match k {
                vfs::Kind::File(stat) => {
                    // a file the run wrote (its edits folder's copy, a folder mount's file) opens on
                    // the disk, so its reader sees later writes, as it would natively. A file only
                    // the repository's store holds reads from a copy: the run's own first write to
                    // it makes the edits folder's copy, which a reader opened before does not see
                    // (an overlay's copy-up). A held landing's file reads as every read of it does.
                    if let Some(Ok(disk)) = vfs::edit_target(&*abs, vfs::Edit::Read) {
                        return run_path_with_cstr(&disk, &|c| self.open_c(c));
                    }
                    let data = vfs::read(&*abs)?;
                    let mut file = File { fd: virtual_fd()?, virtual_stat: None };
                    cvt_r(|| unsafe { sys::fchmod(file.raw(), 0o644 as sys::mode_t) })?;
                    file.write_all(&data)?;
                    file.seek(SeekFrom::Start(0))?;
                    file.virtual_stat = Some(vfs::Stat { len: data.len() as u64, mtime_ns: stat.mtime_ns });
                    Ok(file)
                }
                // open(2) of a folder for reading succeeds on the disk (its reads fail EISDIR; a
                // folder's fd is fsync'd to make its entries durable): the run's edits copy of the
                // folder when there is one (its open's error is the answer, as natively), else, for
                // a folder only the store holds, a folder fd of its own
                vfs::Kind::Dir => {
                    self.access_mode()?;
                    if let Some(Ok(disk)) = vfs::edit_target(&*abs, vfs::Edit::Existing) {
                        return run_path_with_cstr(&disk, &|c| self.open_c(c));
                    }
                    Ok(File { fd: virtual_dir_fd()?, virtual_stat: None })
                }
                vfs::Kind::Missing => Err(io::Error::from(io::ErrorKind::NotFound)),
            };
        }
        if self.read {
            vfs::note(path.as_ref(), b'f');
        }
        run_path_with_cstr(path.as_ref(), &|c| self.open_c(c))
    }

    fn access_mode(&self) -> io::Result<c_int> {
        match (self.read, self.write, self.append) {
            (true, false, false) => Ok(sys::O_RDONLY),
            (false, true, false) => Ok(sys::O_WRONLY),
            (true, true, false) => Ok(sys::O_RDWR),
            (false, _, true) => Ok(sys::O_WRONLY | sys::os::O_APPEND),
            (true, _, true) => Ok(sys::O_RDWR | sys::os::O_APPEND),
            (false, false, false) => {
                if self.create || self.create_new || self.truncate {
                    Err(needs_write())
                } else {
                    Err(io::Error::from_string(io::ErrorKind::InvalidInput, String::from("must specify at least one of read, write, or append access")))
                }
            }
        }
    }

    fn creation_mode(&self) -> io::Result<c_int> {
        match (self.write, self.append) {
            (true, false) => {}
            (false, false) => {
                if self.truncate || self.create || self.create_new {
                    return Err(needs_write());
                }
            }
            (_, true) => {
                if self.truncate && !self.create_new {
                    return Err(io::Error::from_string(io::ErrorKind::InvalidInput, String::from("append and truncate cannot both be enabled")));
                }
            }
        }
        Ok(match (self.create, self.truncate, self.create_new) {
            (false, false, false) => 0,
            (true, false, false) => sys::os::O_CREAT,
            (false, true, false) => sys::os::O_TRUNC,
            (true, true, false) => sys::os::O_CREAT | sys::os::O_TRUNC,
            (_, _, true) => sys::os::O_CREAT | sys::os::O_EXCL,
        })
    }

    fn open_c(&self, path: &CStr) -> io::Result<File> {
        let flags = sys::os::O_CLOEXEC | self.access_mode()? | self.creation_mode()? | (self.custom_flags & !3);
        let mode = self.mode;
        let fd = cvt_r(|| unsafe { sys::open(path.as_ptr(), flags, mode as core::ffi::c_uint) })?;
        Ok(File { fd: unsafe { OwnedFd::from_raw_fd(fd) }, virtual_stat: None })
    }
}

impl Default for OpenOptions {
    fn default() -> OpenOptions {
        OpenOptions::new()
    }
}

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
    fn raw(&self) -> c_int {
        self.fd.as_raw_fd()
    }
    pub fn sync_all(&self) -> io::Result<()> {
        cvt_r(|| unsafe { sys::fsync(self.raw()) })?;
        Ok(())
    }
    pub fn sync_data(&self) -> io::Result<()> {
        self.sync_all()
    }
    pub fn set_len(&self, size: u64) -> io::Result<()> {
        if self.virtual_stat.is_some() {
            return Err(vfs::read_only());
        }
        if size > i64::MAX as u64 {
            return Err(io::Error::from_raw_os_error(sys::os::EINVAL));
        }
        cvt_r(|| unsafe { sys::ftruncate(self.raw(), size as i64) })?;
        Ok(())
    }
    pub fn metadata(&self) -> io::Result<Metadata> {
        if let Some(stat) = self.virtual_stat {
            return Ok(Metadata { st: vfs_stat(&vfs::Kind::File(stat)) });
        }
        let mut st = stat_t::zeroed();
        cvt(unsafe { sys::os::fstat(self.raw(), &mut st as *mut stat_t) })?;
        Ok(Metadata { st })
    }
    pub fn try_clone(&self) -> io::Result<File> {
        Ok(File { fd: self.fd.try_clone()?, virtual_stat: self.virtual_stat })
    }
    pub fn set_permissions(&self, perm: Permissions) -> io::Result<()> {
        cvt_r(|| unsafe { sys::fchmod(self.raw(), perm.mode as sys::mode_t) })?;
        Ok(())
    }
    /// real std sys/fs/unix.rs set_times: fsetattrlist on Apple targets (which sets the creation
    /// time too), elsewhere futimens with UTIME_OMIT for a time left unset
    pub fn set_times(&self, times: FileTimes) -> io::Result<()> {
        cvt(set_fd_times(self.raw(), &times))?;
        Ok(())
    }
    pub fn set_modified(&self, time: SystemTime) -> io::Result<()> {
        self.set_times(FileTimes::new().set_modified(time))
    }
    pub fn lock(&self) -> io::Result<()> {
        cvt(unsafe { sys::flock(self.raw(), sys::os::LOCK_EX) })?;
        Ok(())
    }
    pub fn lock_shared(&self) -> io::Result<()> {
        cvt(unsafe { sys::flock(self.raw(), sys::os::LOCK_SH) })?;
        Ok(())
    }
    pub fn try_lock(&self) -> Result<(), TryLockError> {
        self.try_flock(sys::os::LOCK_EX | sys::os::LOCK_NB)
    }
    pub fn try_lock_shared(&self) -> Result<(), TryLockError> {
        self.try_flock(sys::os::LOCK_SH | sys::os::LOCK_NB)
    }
    fn try_flock(&self, op: c_int) -> Result<(), TryLockError> {
        match cvt(unsafe { sys::flock(self.raw(), op) }) {
            Ok(_) => Ok(()),
            Err(e) => {
                if e.raw_os_error() == Some(sys::os::EWOULDBLOCK) {
                    Err(TryLockError::WouldBlock)
                } else {
                    Err(TryLockError::Error(e))
                }
            }
        }
    }
    pub fn unlock(&self) -> io::Result<()> {
        cvt(unsafe { sys::flock(self.raw(), sys::os::LOCK_UN) })?;
        Ok(())
    }
    fn read_raw(&self, buf: &mut [u8]) -> io::Result<usize> {
        let len = if buf.len() > crate::os::unix::fs::READ_LIMIT { crate::os::unix::fs::READ_LIMIT } else { buf.len() };
        let r = unsafe { sys::read(self.raw(), buf.as_mut_ptr() as *mut c_void, len) };
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(r as usize)
        }
    }
    fn write_raw(&self, buf: &[u8]) -> io::Result<usize> {
        if self.virtual_stat.is_some() {
            return Err(vfs::read_only());
        }
        let len = if buf.len() > crate::os::unix::fs::READ_LIMIT { crate::os::unix::fs::READ_LIMIT } else { buf.len() };
        let r = unsafe { sys::write(self.raw(), buf.as_ptr() as *const c_void, len) };
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(r as usize)
        }
    }
    /// One writev(2) of the buffers (real std's File::write_vectored)
    fn write_vectored_raw(&self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        if self.virtual_stat.is_some() {
            return Err(vfs::read_only());
        }
        io::fd_write_vectored(self.raw(), bufs)
    }
    fn seek_raw(&self, pos: SeekFrom) -> io::Result<u64> {
        let (whence, off) = match pos {
            SeekFrom::Start(o) => (sys::SEEK_SET, o as i64),
            SeekFrom::End(o) => (sys::SEEK_END, o),
            SeekFrom::Current(o) => (sys::SEEK_CUR, o),
        };
        let r = unsafe { sys::lseek(self.raw(), off, whence) };
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(r as u64)
        }
    }
    /// Buffer sized from the file length for read_to_end (as real std does).
    fn size_hint(&self) -> Option<usize> {
        let mut st = stat_t::zeroed();
        if unsafe { sys::os::fstat(self.raw(), &mut st as *mut stat_t) } != 0 {
            return None;
        }
        let pos = unsafe { sys::lseek(self.raw(), 0, sys::SEEK_CUR) };
        if pos < 0 || st.st_size < pos {
            return None;
        }
        Some((st.st_size - pos) as usize)
    }
}

impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_raw(buf)
    }
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        (&*self).read_to_end(buf)
    }
}

impl Read for &File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_raw(buf)
    }
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        if let Some(n) = File::size_hint(*self) {
            buf.reserve(n);
        }
        let start = buf.len();
        let mut chunk = [0u8; 8 * 1024];
        loop {
            match self.read_raw(&mut chunk) {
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
}

impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_raw(buf)
    }
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.write_vectored_raw(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        true
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_raw(buf)
    }
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.write_vectored_raw(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        true
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.seek_raw(pos)
    }
}

impl Seek for &File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.seek_raw(pos)
    }
}

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("File").field("fd", &self.raw()).finish_non_exhaustive()
    }
}

impl AsRawFd for File {
    fn as_raw_fd(&self) -> RawFd {
        self.raw()
    }
}
impl AsFd for File {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
impl FromRawFd for File {
    unsafe fn from_raw_fd(fd: RawFd) -> File {
        File { fd: OwnedFd::from_raw_fd(fd), virtual_stat: None }
    }
}
impl IntoRawFd for File {
    fn into_raw_fd(self) -> RawFd {
        self.fd.into_raw_fd()
    }
}
impl From<File> for OwnedFd {
    fn from(f: File) -> OwnedFd {
        f.fd
    }
}
impl From<OwnedFd> for File {
    fn from(fd: OwnedFd) -> File {
        File { fd, virtual_stat: None }
    }
}
impl crate::io::IsTerminal for File {
    fn is_terminal(&self) -> bool {
        unsafe { sys::isatty(self.raw()) == 1 }
    }
}

// ---- Metadata / FileType / Permissions

#[derive(Clone)]
pub struct Metadata {
    st: stat_t,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct FileType {
    mode: u32,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Permissions {
    mode: u32,
}

fn time_or_unsupported(secs: i64, nanos: i64) -> io::Result<SystemTime> {
    Ok(SystemTime::from_parts(secs, nanos))
}

impl Metadata {
    pub fn file_type(&self) -> FileType {
        FileType { mode: self.st.mode() }
    }
    pub fn is_dir(&self) -> bool {
        self.file_type().is_dir()
    }
    pub fn is_file(&self) -> bool {
        self.file_type().is_file()
    }
    pub fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }
    pub fn len(&self) -> u64 {
        self.st.st_size as u64
    }
    pub fn permissions(&self) -> Permissions {
        Permissions { mode: self.st.mode() }
    }
    pub fn modified(&self) -> io::Result<SystemTime> {
        time_or_unsupported(self.st.st_mtime, self.st.st_mtime_nsec)
    }
    pub fn accessed(&self) -> io::Result<SystemTime> {
        time_or_unsupported(self.st.st_atime, self.st.st_atime_nsec)
    }
    pub fn created(&self) -> io::Result<SystemTime> {
        match self.st.created() {
            Some((s, n)) => time_or_unsupported(s, n),
            None => Err(io::const_error!(io::ErrorKind::Unsupported, "creation time is not available on this platform currently")),
        }
    }
    pub(crate) fn stat(&self) -> &stat_t {
        &self.st
    }
}

impl fmt::Debug for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Metadata")
            .field("file_type", &self.file_type())
            .field("permissions", &self.permissions())
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

/// Times to set on a file (File::set_times); the creation time is set through
/// std::os::darwin::fs::FileTimesExt.
#[derive(Copy, Clone, Debug, Default)]
pub struct FileTimes {
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
    #[cfg(target_vendor = "apple")]
    pub(crate) created: Option<SystemTime>,
}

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
}

/// struct timespec
#[repr(C)]
#[derive(Clone, Copy)]
struct FutimensSpec {
    sec: i64,
    nsec: i64,
}

/// real std's file_time_to_timespec: an unset time is UTIME_OMIT (futimens leaves it as it is)
fn file_time_to_timespec(time: Option<SystemTime>) -> FutimensSpec {
    match time {
        Some(t) => {
            let (secs, nanos) = t.unix_parts();
            FutimensSpec { sec: secs, nsec: nanos as i64 }
        }
        None => FutimensSpec { sec: 0, nsec: UTIME_OMIT },
    }
}

#[cfg(target_vendor = "apple")]
const UTIME_OMIT: i64 = -2;
#[cfg(not(target_vendor = "apple"))]
const UTIME_OMIT: i64 = (1 << 30) - 2;

#[cfg(not(target_vendor = "apple"))]
extern "C" {
    fn futimens(fd: c_int, times: *const FutimensSpec) -> c_int;
    fn utimensat(dirfd: c_int, path: *const c_char, times: *const FutimensSpec, flags: c_int) -> c_int;
}

#[cfg(not(target_vendor = "apple"))]
fn set_fd_times(fd: c_int, times: &FileTimes) -> c_int {
    let spec = [file_time_to_timespec(times.accessed), file_time_to_timespec(times.modified)];
    unsafe { futimens(fd, spec.as_ptr()) }
}

#[cfg(target_vendor = "apple")]
fn set_fd_times(fd: c_int, times: &FileTimes) -> c_int {
    let ta = TimesAttrlist::from_times(times);
    unsafe { fsetattrlist(fd, ta.attrlist(), ta.times_buf(), ta.times_buf_size(), 0) }
}

/// struct attrlist (sys/attr.h)
#[cfg(target_vendor = "apple")]
#[repr(C)]
struct Attrlist {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

#[cfg(target_vendor = "apple")]
const ATTR_BIT_MAP_COUNT: u16 = 5;
#[cfg(target_vendor = "apple")]
const ATTR_CMN_CRTIME: u32 = 0x0000_0200;
#[cfg(target_vendor = "apple")]
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
#[cfg(target_vendor = "apple")]
const ATTR_CMN_ACCTIME: u32 = 0x0000_1000;

#[cfg(target_vendor = "apple")]
extern "C" {
    fn fsetattrlist(fd: c_int, attr_list: *mut c_void, attr_buf: *mut c_void, attr_buf_size: usize, options: u32) -> c_int;
    fn setattrlist(path: *const c_char, attr_list: *mut c_void, attr_buf: *mut c_void, attr_buf_size: usize, options: u32) -> c_int;
}

/// real std sys/fs/unix.rs TimesAttrlist: the times that are set, in the attribute order
/// fsetattrlist reads them (creation, modification, access)
#[cfg(target_vendor = "apple")]
struct TimesAttrlist {
    buf: [FutimensSpec; 3],
    attrlist: Attrlist,
    num_times: usize,
}

#[cfg(target_vendor = "apple")]
impl TimesAttrlist {
    fn from_times(times: &FileTimes) -> Self {
        let mut this = TimesAttrlist {
            buf: [FutimensSpec { sec: 0, nsec: 0 }; 3],
            attrlist: Attrlist { bitmapcount: ATTR_BIT_MAP_COUNT, reserved: 0, commonattr: 0, volattr: 0, dirattr: 0, fileattr: 0, forkattr: 0 },
            num_times: 0,
        };
        for (time, attr) in [(times.created, ATTR_CMN_CRTIME), (times.modified, ATTR_CMN_MODTIME), (times.accessed, ATTR_CMN_ACCTIME)] {
            if time.is_some() {
                this.buf[this.num_times] = file_time_to_timespec(time);
                this.num_times += 1;
                this.attrlist.commonattr |= attr;
            }
        }
        this
    }

    fn attrlist(&self) -> *mut c_void {
        (&raw const self.attrlist).cast::<c_void>().cast_mut()
    }

    fn times_buf(&self) -> *mut c_void {
        self.buf.as_ptr().cast::<c_void>().cast_mut()
    }

    fn times_buf_size(&self) -> usize {
        self.num_times * core::mem::size_of::<FutimensSpec>()
    }
}

impl FileType {
    fn is(&self, kind: u32) -> bool {
        self.mode & sys::S_IFMT == kind
    }
    pub fn is_dir(&self) -> bool {
        self.is(sys::S_IFDIR)
    }
    pub fn is_file(&self) -> bool {
        self.is(sys::S_IFREG)
    }
    pub fn is_symlink(&self) -> bool {
        self.is(sys::S_IFLNK)
    }
    pub(crate) fn kind_fifo(&self) -> bool {
        self.is(sys::S_IFIFO)
    }
    pub(crate) fn kind_socket(&self) -> bool {
        self.is(sys::S_IFSOCK)
    }
    pub(crate) fn kind_char_device(&self) -> bool {
        self.is(sys::S_IFCHR)
    }
    pub(crate) fn kind_block_device(&self) -> bool {
        self.is(sys::S_IFBLK)
    }
}

impl fmt::Debug for FileType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("FileType")
            .field("is_file", &self.is_file())
            .field("is_dir", &self.is_dir())
            .field("is_symlink", &self.is_symlink())
            .finish_non_exhaustive()
    }
}

impl Permissions {
    pub fn readonly(&self) -> bool {
        self.mode & 0o222 == 0
    }
    pub fn set_readonly(&mut self, readonly: bool) {
        if readonly {
            self.mode &= !0o222;
        } else {
            self.mode |= 0o222;
        }
    }
    pub(crate) fn mode_bits(&self) -> u32 {
        self.mode
    }
    pub(crate) fn set_mode_bits(&mut self, mode: u32) {
        self.mode = mode;
    }
    pub(crate) fn from_mode_bits(mode: u32) -> Permissions {
        Permissions { mode }
    }
}

impl fmt::Debug for Permissions {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Permissions").field("readonly", &self.readonly()).finish_non_exhaustive()
    }
}

// ---- directories

pub struct ReadDir {
    dir: *mut c_void, // DIR*; null for a virtual folder
    root: Arc<PathBuf>,
    end: bool,
    /// a virtual folder's entries (name, is folder), taken from the back
    virt: Vec<(Vec<u8>, bool)>,
}

unsafe impl Send for ReadDir {}
unsafe impl Sync for ReadDir {}

pub struct DirEntry {
    root: Arc<PathBuf>,
    name: Vec<u8>,
    d_type: u8,
}

const DT_UNKNOWN: u8 = 0;
const DT_FIFO: u8 = 1;
const DT_CHR: u8 = 2;
const DT_DIR: u8 = 4;
const DT_BLK: u8 = 6;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;
const DT_SOCK: u8 = 12;

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;
    fn next(&mut self) -> Option<io::Result<DirEntry>> {
        if self.end {
            return None;
        }
        if self.dir.is_null() {
            return match self.virt.pop() {
                Some((name, is_dir)) => Some(Ok(DirEntry { root: self.root.clone(), name, d_type: if is_dir { DT_DIR } else { DT_REG } })),
                None => {
                    self.end = true;
                    None
                }
            };
        }
        loop {
            sys::set_errno(0);
            let ent = unsafe { sys::os::readdir(self.dir) };
            if ent.is_null() {
                self.end = true;
                let e = sys::errno();
                if e != 0 {
                    return Some(Err(io::Error::from_raw_os_error(e)));
                }
                return None;
            }
            let (name, d_type) = unsafe {
                let p = (*ent).d_name.as_ptr();
                let n = sys::strlen(p as *const c_char);
                (core::slice::from_raw_parts(p as *const u8, n).to_vec(), (*ent).d_type)
            };
            if name == b"." || name == b".." {
                continue;
            }
            return Some(Ok(DirEntry { root: self.root.clone(), name, d_type }));
        }
    }
}

impl Drop for ReadDir {
    fn drop(&mut self) {
        if !self.dir.is_null() {
            unsafe {
                sys::closedir(self.dir);
            }
        }
    }
}

impl fmt::Debug for ReadDir {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("ReadDir").field(&*self.root).finish()
    }
}

impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.root.join(OsStr::from_raw_bytes(&self.name))
    }
    pub fn file_name(&self) -> OsString {
        OsStr::from_raw_bytes(&self.name).to_os_string()
    }
    pub fn metadata(&self) -> io::Result<Metadata> {
        symlink_metadata(self.path())
    }
    pub fn file_type(&self) -> io::Result<FileType> {
        let mode = match self.d_type {
            DT_FIFO => sys::S_IFIFO,
            DT_CHR => sys::S_IFCHR,
            DT_DIR => sys::S_IFDIR,
            DT_BLK => sys::S_IFBLK,
            DT_REG => sys::S_IFREG,
            DT_LNK => sys::S_IFLNK,
            DT_SOCK => sys::S_IFSOCK,
            _ => return Ok(self.metadata()?.file_type()),
        };
        Ok(FileType { mode })
    }
    pub(crate) fn name_bytes(&self) -> &[u8] {
        &self.name
    }
}

impl fmt::Debug for DirEntry {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("DirEntry").field(&self.path()).finish()
    }
}

#[derive(Debug)]
pub struct DirBuilder {
    mode: u32,
    recursive: bool,
}

impl DirBuilder {
    pub fn new() -> DirBuilder {
        DirBuilder { mode: 0o777, recursive: false }
    }
    pub fn recursive(&mut self, recursive: bool) -> &mut DirBuilder {
        self.recursive = recursive;
        self
    }
    pub(crate) fn set_mode(&mut self, mode: u32) {
        self.mode = mode;
    }
    /// In a virtual folder the folder is made in the edits folder, with every folder above it
    /// it needs there; without one, the disk as before. A virtual folder is on no disk: a mkdir(2)
    /// of the path as given made the overlay's virtual root on the box's disk (Town's confine
    /// made `local/screencap` there at its start with a DirBuilder of mode 0o700), and the box
    /// refused every other overlay lease while it stood (11-28).
    pub fn create<P: AsRef<Path>>(&self, path: P) -> io::Result<()> {
        let path = path.as_ref();
        if let Some(Ok(disk)) = vfs::edit_target(path, vfs::Edit::Dir) {
            return DirBuilder { mode: self.mode, recursive: true }.create_on_disk(&disk);
        }
        self.create_on_disk(path)
    }
    fn create_on_disk(&self, path: &Path) -> io::Result<()> {
        if self.recursive {
            self.create_dir_all(path)
        } else {
            self.mkdir(path)
        }
    }
    fn mkdir(&self, path: &Path) -> io::Result<()> {
        run_path_with_cstr(path, &|c| {
            cvt(unsafe { sys::mkdir(c.as_ptr(), self.mode as sys::mode_t) })?;
            Ok(())
        })
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        if path == Path::new("") {
            return Ok(());
        }
        match self.mkdir(path) {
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
            Some(p) => self.create_dir_all(p)?,
            None => return Err(io::const_error!(io::ErrorKind::Uncategorized, "failed to create whole tree")),
        }
        match self.mkdir(path) {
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
}

impl Default for DirBuilder {
    fn default() -> DirBuilder {
        DirBuilder::new()
    }
}

// ---- free functions

pub fn read<P: AsRef<Path>>(path: P) -> io::Result<Vec<u8>> {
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

pub fn metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    if let Some((abs, k)) = vfs::kind(path.as_ref()) {
        vfs::note(&abs, b'p');
        return match k {
            vfs::Kind::Missing => Err(io::Error::from(io::ErrorKind::NotFound)),
            k => Ok(Metadata { st: vfs_stat(&k) }),
        };
    }
    vfs::note(path.as_ref(), b'p');
    run_path_with_cstr(path.as_ref(), &|c| {
        let mut st = stat_t::zeroed();
        cvt(unsafe { sys::os::stat(c.as_ptr(), &mut st as *mut stat_t) })?;
        Ok(Metadata { st })
    })
}

pub fn symlink_metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    if let Some((abs, _)) = vfs::kind(path.as_ref()) {
        // a symlink the run made in a virtual folder (its edits folder's entry) is a symlink, its
        // target there or not; every other virtual path has none (metadata follows nothing)
        if let Some(Ok(disk)) = vfs::edit_target(&abs, vfs::Edit::Read) {
            if let Ok(meta) = lstat(&disk) {
                if meta.is_symlink() {
                    vfs::note(&abs, b'p');
                    return Ok(meta);
                }
            }
        }
        return metadata(path);
    }
    vfs::note(path.as_ref(), b'p');
    lstat(path.as_ref())
}

fn lstat(path: &Path) -> io::Result<Metadata> {
    run_path_with_cstr(path, &|c| {
        let mut st = stat_t::zeroed();
        cvt(unsafe { sys::os::lstat(c.as_ptr(), &mut st as *mut stat_t) })?;
        Ok(Metadata { st })
    })
}

pub fn exists<P: AsRef<Path>>(path: P) -> io::Result<bool> {
    match metadata(path) {
        Ok(_) => Ok(true),
        Err(e) => {
            if e.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(e)
            }
        }
    }
}

pub fn remove_file<P: AsRef<Path>>(path: P) -> io::Result<()> {
    if let Some(disk) = vfs::edit_target(path.as_ref(), vfs::Edit::Existing) {
        return run_path_with_cstr(&disk?, &|c| {
            cvt(unsafe { sys::unlink(c.as_ptr()) })?;
            Ok(())
        });
    }
    run_path_with_cstr(path.as_ref(), &|c| {
        cvt(unsafe { sys::unlink(c.as_ptr()) })?;
        Ok(())
    })
}

pub fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<()> {
    // within a virtual folder: between the edited files on disk
    let from = match vfs::edit_target(from.as_ref(), vfs::Edit::Existing) {
        Some(d) => d?,
        None => from.as_ref().to_path_buf(),
    };
    let to = match vfs::edit_target(to.as_ref(), vfs::Edit::Replace) {
        Some(d) => d?,
        None => to.as_ref().to_path_buf(),
    };
    run_path_with_cstr(&from, &|a| {
        run_path_with_cstr(&to, &|b| {
            cvt(unsafe { sys::rename(a.as_ptr(), b.as_ptr()) })?;
            Ok(())
        })
    })
}

/// As real std: linkat with flags 0, so a symlink `original` is linked itself, never followed
/// (POSIX leaves that open for link(), and macOS's link() follows it). Android keeps link(),
/// which never follows one there, as real std does.
pub fn hard_link<P: AsRef<Path>, Q: AsRef<Path>>(original: P, link: Q) -> io::Result<()> {
    run_path_with_cstr(original.as_ref(), &|a| {
        run_path_with_cstr(link.as_ref(), &|b| {
            #[cfg(target_os = "android")]
            cvt(unsafe { sys::link(a.as_ptr(), b.as_ptr()) })?;
            #[cfg(not(target_os = "android"))]
            cvt(unsafe { sys::linkat(sys::os::AT_FDCWD, a.as_ptr(), sys::os::AT_FDCWD, b.as_ptr(), 0) })?;
            Ok(())
        })
    })
}

pub fn copy<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<u64> {
    let from = from.as_ref();
    let mut reader = File::open(from)?;
    let meta = reader.metadata()?;
    if !meta.is_file() {
        return Err(io::const_error!(io::ErrorKind::InvalidInput, "the source path is neither a regular file nor a symlink to a regular file"));
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    opts.set_mode(meta.permissions().mode_bits());
    let mut writer = opts.open(to.as_ref())?;
    writer.set_permissions(meta.permissions())?;
    io::copy(&mut reader, &mut writer)
}

/// In a virtual folder: in the edits folder ([`DirBuilder::create`]).
pub fn create_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    DirBuilder::new().create(path.as_ref())
}

pub fn create_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    DirBuilder::new().recursive(true).create(path.as_ref())
}

pub fn remove_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    // in a virtual folder: a folder the run made there (in its edits folder; NotFound without
    // one). It went to rmdir(2) on the virtual path, which is on no disk: NotFound for a folder
    // create_dir had just made (11-25).
    if let Some(disk) = vfs::edit_target(path.as_ref(), vfs::Edit::Existing) {
        return run_path_with_cstr(&disk?, &|c| {
            cvt(unsafe { sys::rmdir(c.as_ptr()) })?;
            Ok(())
        });
    }
    run_path_with_cstr(path.as_ref(), &|c| {
        cvt(unsafe { sys::rmdir(c.as_ptr()) })?;
        Ok(())
    })
}

pub fn remove_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = path.as_ref();
    let meta = symlink_metadata(path)?;
    if meta.is_symlink() {
        remove_file(path)
    } else {
        remove_dir_all_recursive(path)
    }
}

fn remove_dir_all_recursive(path: &Path) -> io::Result<()> {
    for child in read_dir(path)? {
        let child = child?;
        let child_path = child.path();
        if child.file_type()?.is_dir() {
            remove_dir_all_recursive(&child_path)?;
        } else {
            match remove_file(&child_path) {
                Ok(()) => {}
                Err(e) => {
                    if e.kind() != io::ErrorKind::NotFound {
                        return Err(e);
                    }
                }
            }
        }
    }
    match remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) => {
            if e.kind() == io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        }
    }
}

pub fn read_dir<P: AsRef<Path>>(path: P) -> io::Result<ReadDir> {
    let path = path.as_ref();
    if let Some((abs, k)) = vfs::kind(path) {
        vfs::note(&abs, b'd');
        return match k {
            vfs::Kind::Dir => {
                let mut virt = vfs::list(&*abs)?;
                virt.reverse();
                // entries name the path as given (a relative path stays relative, as with the disk)
                Ok(ReadDir { dir: core::ptr::null_mut(), root: Arc::new(path.to_path_buf()), end: false, virt })
            }
            vfs::Kind::File(_) => Err(io::Error::from_raw_os_error(sys::os::ENOTDIR)),
            vfs::Kind::Missing => Err(io::Error::from(io::ErrorKind::NotFound)),
        };
    }
    vfs::note(path, b'd');
    run_path_with_cstr(path, &|c| {
        let dir = unsafe { sys::opendir(c.as_ptr()) };
        if dir.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(ReadDir { dir, root: Arc::new(path.to_path_buf()), end: false, virt: Vec::new() })
    })
}

pub fn canonicalize<P: AsRef<Path>>(path: P) -> io::Result<PathBuf> {
    if let Some((abs, k)) = vfs::kind(path.as_ref()) {
        if matches!(k, vfs::Kind::Missing) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        // lexically: a virtual folder has no symlinks
        let mut out = PathBuf::new();
        for c in abs.components() {
            match c {
                crate::path::Component::ParentDir => {
                    out.pop();
                }
                crate::path::Component::CurDir => {}
                c => out.push(c.as_os_str()),
            }
        }
        return Ok(out);
    }
    run_path_with_cstr(path.as_ref(), &|c| {
        let r = unsafe { sys::realpath(c.as_ptr(), core::ptr::null_mut()) };
        if r.is_null() {
            return Err(io::Error::last_os_error());
        }
        let bytes = unsafe { core::slice::from_raw_parts(r as *const u8, sys::strlen(r)) }.to_vec();
        unsafe { sys::free(r as *mut c_void) };
        Ok(PathBuf::from(OsString::from_bytes_vec(bytes)))
    })
}

pub fn read_link<P: AsRef<Path>>(path: P) -> io::Result<PathBuf> {
    // in a virtual folder: a symlink the run made there is its edits folder's entry; a store file
    // or folder is no link (EINVAL, readlink(2)'s answer for one: 22 on Linux and the Apple OSes)
    if let Some((abs, k)) = vfs::kind(path.as_ref()) {
        return match vfs::edit_target(&abs, vfs::Edit::Read) {
            Some(Ok(disk)) => read_link_disk(&disk),
            _ if matches!(k, vfs::Kind::Missing) => Err(io::Error::from(io::ErrorKind::NotFound)),
            _ => Err(io::Error::from_raw_os_error(22)),
        };
    }
    read_link_disk(path.as_ref())
}

fn read_link_disk(path: &Path) -> io::Result<PathBuf> {
    run_path_with_cstr(path, &|c| {
        let mut buf: Vec<u8> = Vec::with_capacity(256);
        loop {
            let cap = buf.capacity();
            buf.resize(cap, 0);
            let n = unsafe { sys::readlink(c.as_ptr(), buf.as_mut_ptr() as *mut c_char, cap) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            if n < cap {
                buf.truncate(n);
                return Ok(PathBuf::from(OsString::from_bytes_vec(buf)));
            }
            buf.reserve(cap);
        }
    })
}

pub fn set_permissions<P: AsRef<Path>>(path: P, perm: Permissions) -> io::Result<()> {
    run_path_with_cstr(path.as_ref(), &|c| {
        cvt_r(|| unsafe { sys::chmod(c.as_ptr(), perm.mode as sys::mode_t) })?;
        Ok(())
    })
}

fn set_path_times(path: &Path, times: FileTimes, follow_symlinks: bool) -> io::Result<()> {
    run_path_with_cstr(path, &|p| {
        #[cfg(target_vendor = "apple")]
        let result = {
            const FSOPT_NOFOLLOW: u32 = 1;
            let ta = TimesAttrlist::from_times(&times);
            let options = if follow_symlinks { 0 } else { FSOPT_NOFOLLOW };
            unsafe { setattrlist(p.as_ptr(), ta.attrlist(), ta.times_buf(), ta.times_buf_size(), options) }
        };
        #[cfg(not(target_vendor = "apple"))]
        let result = {
            const AT_SYMLINK_NOFOLLOW: c_int = 0x100;
            let spec = [file_time_to_timespec(times.accessed), file_time_to_timespec(times.modified)];
            let flags = if follow_symlinks { 0 } else { AT_SYMLINK_NOFOLLOW };
            unsafe { utimensat(sys::os::AT_FDCWD, p.as_ptr(), spec.as_ptr(), flags) }
        };
        cvt(result)?;
        Ok(())
    })
}

/// rustc 1.99.0 (fs_set_times): Sets a file's timestamps, following symbolic links.
pub fn set_times<P: AsRef<Path>>(path: P, times: FileTimes) -> io::Result<()> {
    set_path_times(path.as_ref(), times, true)
}

/// rustc 1.99.0 (fs_set_times): Sets a file's timestamps without following the final symbolic link.
pub fn set_times_nofollow<P: AsRef<Path>>(path: P, times: FileTimes) -> io::Result<()> {
    set_path_times(path.as_ref(), times, false)
}

// chown(2), lchown(2) and fchown(2), as real std's sys fs: `u32::MAX` (-1) leaves that id as it is.
pub(crate) fn chown_raw(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    run_path_with_cstr(path, &|c| {
        cvt(unsafe { sys::chown(c.as_ptr(), uid as sys::uid_t, gid as sys::gid_t) })?;
        Ok(())
    })
}

pub(crate) fn lchown_raw(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    run_path_with_cstr(path, &|c| {
        cvt(unsafe { sys::lchown(c.as_ptr(), uid as sys::uid_t, gid as sys::gid_t) })?;
        Ok(())
    })
}

pub(crate) fn fchown_raw(fd: RawFd, uid: u32, gid: u32) -> io::Result<()> {
    cvt(unsafe { sys::fchown(fd, uid as sys::uid_t, gid as sys::gid_t) })?;
    Ok(())
}

/// Deprecated alias of `os::unix::fs::symlink` (rustc library/std/src/fs.rs `soft_link`).
#[deprecated(since = "1.1.0", note = "replaced with std::os::unix::fs::symlink and std::os::windows::fs::{symlink_file, symlink_dir}")]
pub fn soft_link<P: AsRef<Path>, Q: AsRef<Path>>(original: P, link: Q) -> io::Result<()> {
    symlink_raw(original.as_ref(), link.as_ref())
}

pub(crate) fn symlink_raw(original: &Path, link: &Path) -> io::Result<()> {
    // a link made in a virtual folder: in the run's edits folder (read-only without one), as a
    // file it creates there; `original` is kept as written (the link's text, resolved by whoever
    // follows it). Over a file or folder the virtual folder has: EEXIST (17 on Linux and the
    // Apple OSes), as symlink(2) answers.
    let link = match vfs::kind(link) {
        Some((_, k)) if !matches!(k, vfs::Kind::Missing) => return Err(io::Error::from_raw_os_error(17)),
        Some((abs, _)) => vfs::edit_target(&abs, vfs::Edit::Replace).unwrap_or_else(|| Err(vfs::read_only()))?,
        None => link.to_path_buf(),
    };
    run_path_with_cstr(original, &|a| {
        run_path_with_cstr(&link, &|b| {
            cvt(unsafe { sys::symlink(a.as_ptr(), b.as_ptr()) })?;
            Ok(())
        })
    })
}

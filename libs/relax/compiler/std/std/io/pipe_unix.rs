//! Anonymous pipes (real std's io::pipe, PipeReader, PipeWriter; unix: pipe2 with O_CLOEXEC on
//! Linux, pipe + FD_CLOEXEC on macOS). The fd conversions are in os/fd.rs style below, the Stdio ones
//! in process_unix.rs.

use core::ffi::{c_int, c_void};
use core::fmt;

use super::{PipeReader, PipeWriter};
use crate::io::{IoSlice, Result};
use crate::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use crate::sys;

/// Real std's unix Pipe is a FileDesc(OwnedFd); Debug prints the same nesting.
pub(super) struct Pipe(OwnedFd);

impl fmt::Debug for Pipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("FileDesc").field(&self.0).finish()
    }
}

/// An anonymous pipe: (read end, write end), both close-on-exec.
pub(super) fn pipe() -> Result<(Pipe, Pipe)> {
    let mut fds = [0 as c_int; 2];
    unsafe {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            if sys::pipe2(fds.as_mut_ptr(), sys::os::O_CLOEXEC) < 0 {
                return Err(crate::io::Error::last_os_error());
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            if sys::pipe(fds.as_mut_ptr()) < 0 {
                return Err(crate::io::Error::last_os_error());
            }
        }
        let r = OwnedFd::from_raw_fd(fds[0]);
        let w = OwnedFd::from_raw_fd(fds[1]);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            for fd in [fds[0], fds[1]] {
                if sys::fcntl(fd, sys::F_SETFD, sys::FD_CLOEXEC) < 0 {
                    return Err(crate::io::Error::last_os_error());
                }
            }
        }
        Ok((Pipe(r), Pipe(w)))
    }
}

/// real std caps one read/write at this many bytes (macOS rejects larger counts)
const READ_LIMIT: usize = crate::os::unix::fs::READ_LIMIT;

fn read_fd(fd: RawFd, buf: &mut [u8]) -> Result<usize> {
    let len = if buf.len() > READ_LIMIT { READ_LIMIT } else { buf.len() };
    let n = unsafe { sys::read(fd, buf.as_mut_ptr() as *mut c_void, len) };
    if n < 0 { Err(crate::io::Error::last_os_error()) } else { Ok(n as usize) }
}

fn write_fd(fd: RawFd, buf: &[u8]) -> Result<usize> {
    let len = if buf.len() > READ_LIMIT { READ_LIMIT } else { buf.len() };
    let n = unsafe { sys::write(fd, buf.as_ptr() as *const c_void, len) };
    if n < 0 { Err(crate::io::Error::last_os_error()) } else { Ok(n as usize) }
}

impl Pipe {
    pub(super) fn try_clone(&self) -> Result<Pipe> {
        self.0.try_clone().map(Pipe)
    }
    pub(super) fn read(&self, buf: &mut [u8]) -> Result<usize> {
        read_fd(self.0.as_raw_fd(), buf)
    }
    pub(super) fn write(&self, buf: &[u8]) -> Result<usize> {
        write_fd(self.0.as_raw_fd(), buf)
    }
    pub(super) fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        crate::io::fd_write_vectored(self.0.as_raw_fd(), bufs)
    }
    pub(super) fn is_write_vectored(&self) -> bool {
        true
    }
    pub(super) fn flush(&self) -> Result<()> {
        Ok(())
    }
}

impl AsRawFd for PipeReader {
    fn as_raw_fd(&self) -> RawFd {
        self.0 .0.as_raw_fd()
    }
}
impl AsRawFd for PipeWriter {
    fn as_raw_fd(&self) -> RawFd {
        self.0 .0.as_raw_fd()
    }
}
impl FromRawFd for PipeReader {
    unsafe fn from_raw_fd(fd: RawFd) -> PipeReader {
        PipeReader(Pipe(OwnedFd::from_raw_fd(fd)))
    }
}
impl FromRawFd for PipeWriter {
    unsafe fn from_raw_fd(fd: RawFd) -> PipeWriter {
        PipeWriter(Pipe(OwnedFd::from_raw_fd(fd)))
    }
}
impl IntoRawFd for PipeReader {
    fn into_raw_fd(self) -> RawFd {
        self.0 .0.into_raw_fd()
    }
}
impl IntoRawFd for PipeWriter {
    fn into_raw_fd(self) -> RawFd {
        self.0 .0.into_raw_fd()
    }
}
impl AsFd for PipeReader {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0 .0.as_fd()
    }
}
impl AsFd for PipeWriter {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0 .0.as_fd()
    }
}
impl From<PipeReader> for OwnedFd {
    fn from(p: PipeReader) -> OwnedFd {
        p.0 .0
    }
}
impl From<PipeWriter> for OwnedFd {
    fn from(p: PipeWriter) -> OwnedFd {
        p.0 .0
    }
}
impl From<OwnedFd> for PipeReader {
    fn from(fd: OwnedFd) -> PipeReader {
        PipeReader(Pipe(fd))
    }
}
impl From<OwnedFd> for PipeWriter {
    fn from(fd: OwnedFd) -> PipeWriter {
        PipeWriter(Pipe(fd))
    }
}

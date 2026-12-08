//! Anonymous pipes (real std's io::pipe, PipeReader, PipeWriter). The OS half is selected here:
//! pipe_unix.rs (pipe2 / pipe + FD_CLOEXEC), pipe_windows.rs (CreatePipe) or pipe_web.rs (none can
//! be made); all expose the same public API.

#[cfg(unix)]
#[path = "pipe_unix.rs"]
mod imp;
#[cfg(windows)]
#[path = "pipe_windows.rs"]
mod imp;
#[cfg(target_family = "wasm")]
#[path = "pipe_web.rs"]
mod imp;

use core::fmt;
use crate::io::{IoSlice, IoSliceMut, Read, Result, Write};

pub struct PipeReader(imp::Pipe);
pub struct PipeWriter(imp::Pipe);

impl fmt::Debug for PipeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PipeReader").field(&self.0).finish()
    }
}
impl fmt::Debug for PipeWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PipeWriter").field(&self.0).finish()
    }
}

/// Creates an anonymous pipe and returns its read and write ends.
pub fn pipe() -> Result<(PipeReader, PipeWriter)> {
    imp::pipe().map(|(r, w)| (PipeReader(r), PipeWriter(w)))
}

impl PipeReader {
    pub fn try_clone(&self) -> Result<PipeReader> {
        self.0.try_clone().map(PipeReader)
    }
    #[cfg(target_family = "wasm")]
    pub(crate) fn diverge(&self) -> ! {
        self.0.diverge()
    }
}
impl PipeWriter {
    pub fn try_clone(&self) -> Result<PipeWriter> {
        self.0.try_clone().map(PipeWriter)
    }
    #[cfg(target_family = "wasm")]
    pub(crate) fn diverge(&self) -> ! {
        self.0.diverge()
    }
}

impl Read for &PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.0.read(buf)
    }
    #[cfg(not(target_family = "wasm"))]
    fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> Result<usize> {
        for b in bufs.iter_mut() {
            if !b.is_empty() {
                return self.read(&mut **b);
            }
        }
        Ok(0)
    }
    #[cfg(target_family = "wasm")]
    fn read_vectored(&mut self, _: &mut [IoSliceMut<'_>]) -> Result<usize> {
        self.0.diverge()
    }
}
impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        (&*self).read(buf)
    }
    fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> Result<usize> {
        (&*self).read_vectored(bufs)
    }
}
impl Write for &PipeWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.0.write(buf)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        self.0.write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
    fn flush(&mut self) -> Result<()> {
        self.0.flush()
    }
}
impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        (&*self).write(buf)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        (&*self).write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
    fn flush(&mut self) -> Result<()> {
        (&*self).flush()
    }
}

//! Anonymous pipes, web half (rustc's sys/pipe/unsupported.rs: `Pipe(!)`): none can be made, so
//! the ends are uninhabited. Same public API as pipe_unix.rs / pipe_windows.rs.

use core::fmt;

use crate::io::{IoSlice, Result};

pub(super) struct Pipe(!);

impl fmt::Debug for Pipe {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
    }
}

pub(super) fn pipe() -> Result<(Pipe, Pipe)> {
    Err(crate::io::Error::UNSUPPORTED_PLATFORM)
}

impl Pipe {
    pub(super) fn diverge(&self) -> ! {
        self.0
    }
    pub(super) fn try_clone(&self) -> Result<Pipe> {
        self.0
    }
    pub(super) fn read(&self, _: &mut [u8]) -> Result<usize> {
        self.0
    }
    pub(super) fn write(&self, _: &[u8]) -> Result<usize> {
        self.0
    }
    pub(super) fn write_vectored(&self, _: &[IoSlice<'_>]) -> Result<usize> {
        self.0
    }
    pub(super) fn is_write_vectored(&self) -> bool {
        false
    }
    pub(super) fn flush(&self) -> Result<()> {
        self.0
    }
}

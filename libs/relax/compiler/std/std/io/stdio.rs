//! stdin/stdout/stderr. stdout is line-buffered (LineWriter) behind a reentrant lock, stderr
//! is unbuffered, stdin is a BufReader behind a Mutex: the same structure as real std, so
//! output interleaving matches.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;

use super::{BufRead, BufReader, Error, IoSlice, LineWriter, Lines, Read, Result, Write};
use crate::sync::{Mutex, MutexGuard, OnceLock, ReentrantLock, ReentrantLockGuard};
use crate::sys;

/// Standard stream writer (0 stdin, 1 stdout, 2 stderr); a closed stream counts as success,
/// like real std (sys::stdio_write / stdio_read).
struct Raw {
    fd: i32,
}

impl Write for Raw {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        sys::stdio_write(self.fd, buf).map_err(Error::from_raw_os_error)
    }
    /// Real std's unix stdio: one writev(2), a closed stream taking every byte (handle_ebadf).
    /// Elsewhere the trait's default, as real std's Windows stdio.
    #[cfg(unix)]
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        match super::fd_write_vectored(self.fd, bufs) {
            Err(e) if e.raw_os_error() == Some(sys::os::EBADF) => Ok(bufs.iter().map(|b| b.len()).sum()),
            r => r,
        }
    }
    #[cfg(unix)]
    fn is_write_vectored(&self) -> bool {
        true
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Read for Raw {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        sys::stdio_read(self.fd, buf).map_err(Error::from_raw_os_error)
    }
}

type StdoutCell = ReentrantLock<RefCell<LineWriter<Raw>>>;
type StderrCell = ReentrantLock<RefCell<Raw>>;

static STDOUT: OnceLock<StdoutCell> = OnceLock::new();
static STDERR: OnceLock<StderrCell> = OnceLock::new();
static STDIN: OnceLock<Mutex<BufReader<Raw>>> = OnceLock::new();

fn stdout_cell() -> &'static StdoutCell {
    STDOUT.get_or_init(|| {
        // the buffered tail goes out however the process ends: main returning or panicking
        // (rustc's lang_start runs rt::cleanup after main) or process::exit. The loader runs the
        // program's atexit handlers at its exit (relax-compiler os/proc.rs program_atexit).
        #[cfg(any(unix, windows))]
        unsafe {
            atexit(flush_at_exit);
        }
        ReentrantLock::new(RefCell::new(LineWriter::new(Raw { fd: 1 })))
    })
}

#[cfg(any(unix, windows))]
extern "C" {
    fn atexit(f: extern "C" fn()) -> i32;
}

#[cfg(any(unix, windows))]
extern "C" fn flush_at_exit() {
    cleanup();
}

fn stderr_cell() -> &'static StderrCell {
    STDERR.get_or_init(|| ReentrantLock::new(RefCell::new(Raw { fd: 2 })))
}

fn stdin_cell() -> &'static Mutex<BufReader<Raw>> {
    STDIN.get_or_init(|| Mutex::new(BufReader::with_capacity(8 * 1024, Raw { fd: 0 })))
}

pub struct Stdout {
    inner: &'static StdoutCell,
}

pub struct StdoutLock<'a> {
    inner: ReentrantLockGuard<'a, RefCell<LineWriter<Raw>>>,
}

pub struct Stderr {
    inner: &'static StderrCell,
}

pub struct StderrLock<'a> {
    inner: ReentrantLockGuard<'a, RefCell<Raw>>,
}

// library/std/src/io/stdio.rs:775-1075
impl crate::panic::UnwindSafe for Stdout {}
impl crate::panic::RefUnwindSafe for Stdout {}
impl crate::panic::UnwindSafe for StdoutLock<'_> {}
impl crate::panic::RefUnwindSafe for StdoutLock<'_> {}
impl crate::panic::UnwindSafe for Stderr {}
impl crate::panic::RefUnwindSafe for Stderr {}
impl crate::panic::UnwindSafe for StderrLock<'_> {}
impl crate::panic::RefUnwindSafe for StderrLock<'_> {}

pub struct Stdin {
    inner: &'static Mutex<BufReader<Raw>>,
}

pub struct StdinLock<'a> {
    inner: MutexGuard<'a, BufReader<Raw>>,
}

pub fn stdout() -> Stdout {
    Stdout { inner: stdout_cell() }
}

pub fn stderr() -> Stderr {
    Stderr { inner: stderr_cell() }
}

pub fn stdin() -> Stdin {
    Stdin { inner: stdin_cell() }
}

impl Stdout {
    pub fn lock(&self) -> StdoutLock<'static> {
        StdoutLock { inner: self.inner.lock() }
    }
}

impl Stderr {
    pub fn lock(&self) -> StderrLock<'static> {
        StderrLock { inner: self.inner.lock() }
    }
}

impl Stdin {
    pub fn lock(&self) -> StdinLock<'static> {
        StdinLock { inner: self.inner.lock().unwrap_or_else(|e| e.into_inner()) }
    }
    pub fn read_line(&self, buf: &mut String) -> Result<usize> {
        self.lock().read_line(buf)
    }
    pub fn lines(self) -> Lines<StdinLock<'static>> {
        self.lock().lines()
    }
}

impl Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        (&*self).write(buf)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        (&*self).write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        (&&*self).is_write_vectored()
    }
    fn flush(&mut self) -> Result<()> {
        (&*self).flush()
    }
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        (&*self).write_all(buf)
    }
    fn write_fmt(&mut self, args: fmt::Arguments) -> Result<()> {
        (&*self).write_fmt(args)
    }
}

impl Write for &Stdout {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.lock().write(buf)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        self.lock().write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.lock().is_write_vectored()
    }
    fn flush(&mut self) -> Result<()> {
        self.lock().flush()
    }
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.lock().write_all(buf)
    }
    fn write_fmt(&mut self, args: fmt::Arguments) -> Result<()> {
        self.lock().write_fmt(args)
    }
}

impl<'a> Write for StdoutLock<'a> {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.inner.borrow_mut().write(buf)
    }
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.inner.borrow_mut().write_all(buf)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        self.inner.borrow_mut().write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.borrow_mut().is_write_vectored()
    }
    fn flush(&mut self) -> Result<()> {
        self.inner.borrow_mut().flush()
    }
}

impl Write for Stderr {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        (&*self).write(buf)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        (&*self).write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        (&&*self).is_write_vectored()
    }
    fn flush(&mut self) -> Result<()> {
        (&*self).flush()
    }
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        (&*self).write_all(buf)
    }
    fn write_fmt(&mut self, args: fmt::Arguments) -> Result<()> {
        (&*self).write_fmt(args)
    }
}

impl Write for &Stderr {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.lock().write(buf)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        self.lock().write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.lock().is_write_vectored()
    }
    fn flush(&mut self) -> Result<()> {
        self.lock().flush()
    }
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.lock().write_all(buf)
    }
    fn write_fmt(&mut self, args: fmt::Arguments) -> Result<()> {
        self.lock().write_fmt(args)
    }
}

impl<'a> Write for StderrLock<'a> {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.inner.borrow_mut().write(buf)
    }
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.inner.borrow_mut().write_all(buf)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        self.inner.borrow_mut().write_vectored(bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.borrow_mut().is_write_vectored()
    }
    fn flush(&mut self) -> Result<()> {
        self.inner.borrow_mut().flush()
    }
}

impl Read for Stdin {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.lock().read(buf)
    }
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> Result<usize> {
        self.lock().read_to_end(buf)
    }
}

impl<'a> Read for StdinLock<'a> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.inner.read(buf)
    }
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> Result<usize> {
        self.inner.read_to_end(buf)
    }
}

impl<'a> BufRead for StdinLock<'a> {
    fn fill_buf(&mut self) -> Result<&[u8]> {
        self.inner.fill_buf()
    }
    fn consume(&mut self, amt: usize) {
        self.inner.consume(amt)
    }
}

impl fmt::Debug for Stdout {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Stdout").finish_non_exhaustive()
    }
}
impl fmt::Debug for StdoutLock<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("StdoutLock").finish_non_exhaustive()
    }
}
impl fmt::Debug for Stderr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Stderr").finish_non_exhaustive()
    }
}
impl fmt::Debug for StderrLock<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("StderrLock").finish_non_exhaustive()
    }
}
impl fmt::Debug for Stdin {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Stdin").finish_non_exhaustive()
    }
}
impl fmt::Debug for StdinLock<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("StdinLock").finish_non_exhaustive()
    }
}

/// print!/println! land here (frontend lowering, coord.md S2).
pub fn _print(args: fmt::Arguments) {
    #[cfg(relax_standalone)]
    if (Raw { fd: 1 }).write_fmt(args).is_err() {
        crate::process::abort();
    }
    #[cfg(not(relax_standalone))]
    if let Err(e) = stdout().write_fmt(args) {
        panic!("failed printing to stdout: {}", e);
    }
}

/// eprint!/eprintln! land here.
pub fn _eprint(args: fmt::Arguments) {
    #[cfg(relax_standalone)]
    if (Raw { fd: 2 }).write_fmt(args).is_err() {
        crate::process::abort();
    }
    #[cfg(not(relax_standalone))]
    if let Err(e) = stderr().write_fmt(args) {
        panic!("failed printing to stderr: {}", e);
    }
}

/// Flushes stdout: process::exit calls it, and so does the program's exit (stdout_cell's atexit
/// handler); real std does it in rt::cleanup.
pub fn cleanup() {
    if let Some(cell) = STDOUT.get() {
        if let Some(guard) = cell.try_lock() {
            let _ = guard.borrow_mut().flush();
        }
    }
}

pub trait IsTerminal {
    fn is_terminal(&self) -> bool;
}

impl<T: IsTerminal + ?Sized> IsTerminal for &T {
    fn is_terminal(&self) -> bool {
        (**self).is_terminal()
    }
}

impl IsTerminal for Stdin {
    fn is_terminal(&self) -> bool {
        sys::stdio_is_terminal(0)
    }
}
impl IsTerminal for StdinLock<'_> {
    fn is_terminal(&self) -> bool {
        sys::stdio_is_terminal(0)
    }
}
impl IsTerminal for Stdout {
    fn is_terminal(&self) -> bool {
        sys::stdio_is_terminal(1)
    }
}
impl IsTerminal for StdoutLock<'_> {
    fn is_terminal(&self) -> bool {
        sys::stdio_is_terminal(1)
    }
}
impl IsTerminal for Stderr {
    fn is_terminal(&self) -> bool {
        sys::stdio_is_terminal(2)
    }
}
impl IsTerminal for StderrLock<'_> {
    fn is_terminal(&self) -> bool {
        sys::stdio_is_terminal(2)
    }
}

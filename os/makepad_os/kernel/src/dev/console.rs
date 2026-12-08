//! The kernel console: every line `kprintln!` formats goes to the serial line, to a RAM ring
//! and, until the image takes the screen, to the boot framebuffer as 8x16 text.
//!
//! No sink can hold the kernel up. The serial line bounds its own waits (`serial`), the ring
//! is memory, and the screen is only ever written: text never scrolls (a scroll would read the
//! write-combining framebuffer back, or copy megabytes per line). At the last row the cursor
//! wraps to row 0; the row it enters is cleared, and the row after it carries a marker bar, so
//! the newest line is always the one just above the bar.
//!
//! The screen belongs to the console from boot until the image is handed the framebuffer
//! through PAL; from then on the console is quiet there. The fatal path takes the screen back
//! without asking anyone, shows the panic and, on real hardware, holds it for a while before
//! the reset.
//!
//! Cost per line: its bytes to each sink, one text row of pixel writes for the row it opens
//! and 128 pixel writes per character, on the core that prints. The Hard-RT core prints
//! nothing while it is in RT mode.

use super::font8x16::{GLYPH_HEIGHT, GLYPH_WIDTH};
use super::gop::{self, Framebuffer};
use super::serial;
use crate::arch::x86_64::{KLock, RacyCell};
use core::fmt;

/// The RAM ring keeps this much of the newest console text.
pub const RING_LEN: usize = 64 << 10;
/// One formatted line reaches the sinks in pieces of at most this many bytes.
pub const LINE_MAX: usize = 256;
/// How long a panic stays on a real machine's screen before the reset.
#[cfg(not(feature = "selftest"))]
const FATAL_HOLD_US: u64 = 10_000_000;
const MARKER_HEIGHT: u32 = 2;

/// The last `N` bytes written.
pub struct TextRing<const N: usize> {
    buf: [u8; N],
    written: u64,
}

impl<const N: usize> TextRing<N> {
    pub const fn new() -> Self {
        Self { buf: [0; N], written: 0 }
    }

    pub fn push(&mut self, mut bytes: &[u8]) {
        if bytes.len() > N {
            self.written += (bytes.len() - N) as u64;
            bytes = &bytes[bytes.len() - N..];
        }
        let at = (self.written % N as u64) as usize;
        let first = bytes.len().min(N - at);
        self.buf[at..at + first].copy_from_slice(&bytes[..first]);
        self.buf[..bytes.len() - first].copy_from_slice(&bytes[first..]);
        self.written += bytes.len() as u64;
    }

    /// Every byte ever pushed, kept or not.
    #[cfg(feature = "selftest")]
    pub fn written(&self) -> u64 {
        self.written
    }

    /// The kept text, oldest part first: `(older, newer)`.
    pub fn text(&self) -> (&[u8], &[u8]) {
        if self.written <= N as u64 {
            (&self.buf[..self.written as usize], &[])
        } else {
            let at = (self.written % N as u64) as usize;
            (&self.buf[at..], &self.buf[..at])
        }
    }
}

/// Where the next character goes on a screen of `cols` x `rows` cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleGrid {
    pub cols: u32,
    pub rows: u32,
    pub cursor_row: u32,
    cursor_col: u32,
}

impl ConsoleGrid {
    /// The grid of a `width` x `height` pixel surface; `None` when it has no room for one
    /// text row and its marker row.
    pub fn new(width: u32, height: u32) -> Option<Self> {
        let (cols, rows) = (width / GLYPH_WIDTH as u32, height / GLYPH_HEIGHT as u32);
        (cols >= 1 && rows >= 2).then_some(Self { cols, rows, cursor_row: 0, cursor_col: 0 })
    }

    /// The row after the cursor's, which carries the marker bar: row 0 after the last row.
    pub fn marker_row(&self) -> u32 {
        (self.cursor_row + 1) % self.rows
    }

    /// Moves the cursor to the start of the next row, wrapping to row 0 after the last.
    fn next_row(&mut self) {
        self.cursor_row = self.marker_row();
        self.cursor_col = 0;
    }
}

/// The console's text on a framebuffer.
pub struct Screen {
    fb: Framebuffer,
    grid: ConsoleGrid,
    owned: bool,
    fg: u32,
    bg: u32,
    marker: u32,
}

impl Screen {
    /// Takes the whole surface: cleared, cursor on row 0, the marker on row 1.
    pub fn new(fb: Framebuffer) -> Option<Self> {
        let grid = ConsoleGrid::new(fb.width, fb.height)?;
        let mut screen = Self { fb, grid, owned: true, fg: fb.pack(208, 208, 208), bg: fb.pack(0, 0, 0), marker: fb.pack(64, 160, 255) };
        screen.clear();
        Some(screen)
    }

    pub fn owned(&self) -> bool {
        self.owned
    }

    #[cfg(feature = "selftest")]
    pub fn grid(&self) -> ConsoleGrid {
        self.grid
    }

    fn row_y(row: u32) -> u32 {
        row * GLYPH_HEIGHT as u32
    }

    fn draw_marker(&self) {
        let y = Self::row_y(self.grid.marker_row());
        self.fb.fill_rect(0, y, self.fb.width, GLYPH_HEIGHT as u32, self.bg);
        self.fb.fill_rect(0, y + (GLYPH_HEIGHT as u32 - MARKER_HEIGHT) / 2, self.fb.width, MARKER_HEIGHT, self.marker);
    }

    fn clear(&mut self) {
        self.fb.fill_rect(0, 0, self.fb.width, self.fb.height, self.bg);
        self.grid.cursor_row = 0;
        self.grid.cursor_col = 0;
        self.draw_marker();
    }

    /// Opens the next row: the row entered held only the marker bar, which goes; the row
    /// after it is cleared and gets the bar.
    fn open_next_row(&mut self) {
        self.grid.next_row();
        let y = Self::row_y(self.grid.cursor_row);
        self.fb.fill_rect(0, y + (GLYPH_HEIGHT as u32 - MARKER_HEIGHT) / 2, self.fb.width, MARKER_HEIGHT, self.bg);
        self.draw_marker();
    }

    /// Draws text at the cursor. Nothing once the screen was given away.
    pub fn write(&mut self, bytes: &[u8]) {
        if !self.owned {
            return;
        }
        for &byte in bytes {
            match byte {
                b'\n' => self.open_next_row(),
                b'\r' => {}
                _ => {
                    if self.grid.cursor_col == self.grid.cols {
                        self.open_next_row();
                    }
                    self.fb.draw_glyph(self.grid.cursor_col * GLYPH_WIDTH as u32, Self::row_y(self.grid.cursor_row), byte, self.fg, self.bg);
                    self.grid.cursor_col += 1;
                }
            }
        }
    }

    /// Gives the surface away, black as its next owner expects it. False when it was given
    /// away before.
    pub fn release(&mut self) -> bool {
        let was_owned = self.owned;
        if was_owned {
            self.fb.fill_rect(0, 0, self.fb.width, self.fb.height, self.fb.pack(0, 0, 0));
            self.owned = false;
        }
        was_owned
    }

    /// Takes the surface back for a panic, whoever draws on it: cleared to a colour of its
    /// own, cursor on row 0.
    pub fn reclaim(&mut self) {
        self.owned = true;
        self.fg = self.fb.pack(255, 255, 255);
        self.bg = self.fb.pack(96, 0, 0);
        self.marker = self.fb.pack(255, 208, 0);
        self.clear();
    }
}

struct Console {
    ring: TextRing<RING_LEN>,
    screen: Option<Screen>,
}

/// Serialises whole lines between cores. The state sits beside the lock, not inside it: the
/// fatal path writes without the lock when it cannot have it.
static LOCK: KLock<()> = KLock::new(());
static CONSOLE: RacyCell<Console> = RacyCell::new(Console { ring: TextRing::new(), screen: None });

impl Console {
    fn emit(&mut self, bytes: &[u8]) {
        serial::write_text(bytes);
        self.ring.push(bytes);
        if let Some(screen) = &mut self.screen {
            screen.write(bytes);
        }
    }
}

/// Collects formatted text into pieces of at most `LINE_MAX` bytes, so a line reaches the
/// serial line under one lock hold and text of any length loses nothing.
struct LineWriter<'a> {
    console: &'a mut Console,
    buf: [u8; LINE_MAX],
    len: usize,
}

impl LineWriter<'_> {
    fn flush(&mut self) {
        self.console.emit(&self.buf[..self.len]);
        self.len = 0;
    }
}

impl fmt::Write for LineWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut rest = s.as_bytes();
        while !rest.is_empty() {
            if self.len == LINE_MAX {
                self.flush();
            }
            let n = rest.len().min(LINE_MAX - self.len);
            self.buf[self.len..self.len + n].copy_from_slice(&rest[..n]);
            self.len += n;
            rest = &rest[n..];
        }
        Ok(())
    }
}

/// Formats to every sink, whole and never interleaved with another core's text.
pub fn print(args: fmt::Arguments) {
    let _lock = LOCK.lock();
    let mut line = LineWriter { console: unsafe { &mut *CONSOLE.get() }, buf: [0; LINE_MAX], len: 0 };
    let _ = fmt::Write::write_fmt(&mut line, args);
    line.flush();
}

/// Starts drawing on the boot framebuffer, beginning with what was printed before it was
/// known. Called once, on the boot core.
pub fn attach_framebuffer() {
    let Some(mut screen) = gop::framebuffer().and_then(Screen::new) else { return };
    let _lock = LOCK.lock();
    let console = unsafe { &mut *CONSOLE.get() };
    let (older, newer) = console.ring.text();
    screen.write(older);
    screen.write(newer);
    console.screen = Some(screen);
}

/// The screen goes to someone else (the image, through PAL): the console clears it and stays
/// off it from here on.
pub fn release_framebuffer() {
    let _lock = LOCK.lock();
    if let Some(screen) = unsafe { &mut (*CONSOLE.get()).screen } {
        screen.release();
    }
}

/// Runs `f` on the ring's text, oldest part first.
pub fn with_ring<R>(f: impl FnOnce(&[u8], &[u8]) -> R) -> R {
    let _lock = LOCK.lock();
    let (older, newer) = unsafe { &*CONSOLE.get() }.ring.text();
    f(older, newer)
}

/// Bytes the console was ever given.
#[cfg(feature = "selftest")]
pub fn ring_written() -> u64 {
    let _lock = LOCK.lock();
    unsafe { &*CONSOLE.get() }.ring.written()
}

/// The kernel is ending: takes the screen back, whoever holds it and whatever the lock's
/// state (the core that panicked may hold it itself).
pub fn fatal_begin() {
    let _lock = LOCK.try_lock();
    if let Some(screen) = unsafe { &mut (*CONSOLE.get()).screen } {
        screen.reclaim();
    }
}

/// Fatal text for the ring and, when `on_screen`, the screen. The serial line is the
/// caller's (`serial::RawWriter`).
pub fn fatal_write(text: &str, on_screen: bool) {
    let _lock = LOCK.try_lock();
    let console = unsafe { &mut *CONSOLE.get() };
    console.ring.push(text.as_bytes());
    if let Some(screen) = console.screen.as_mut().filter(|_| on_screen) {
        screen.write(text.as_bytes());
    }
}

/// Keeps a panic readable on a real machine's screen before the reset. Returns at once under
/// a hypervisor (nobody watches that screen, and the run should end) and without a screen.
#[cfg(not(feature = "selftest"))]
pub fn fatal_hold() {
    use crate::arch::x86_64::{cpuid, time};
    let on_screen = unsafe { &*CONSOLE.get() }.screen.as_ref().is_some_and(Screen::owned);
    // CPUID.1:ECX[31] is set by every hypervisor and clear on real hardware.
    if on_screen && cpuid(1, 0).2 & (1 << 31) == 0 {
        time::delay_us(FATAL_HOLD_US);
    }
}

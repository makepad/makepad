//! The kernel console: every line `kprintln!` formats goes to the serial line, to a RAM ring
//! and, until the image takes the screen, to the boot framebuffer as 8x16 text.
//!
//! Writers publish fixed-sized chunks. A sleeping mutex serialises the RAM ring and
//! GOP drawing, and a separate queue feeds the serial FIFO. The terminal owner
//! can draw through its own framebuffer view even if a normal sink holder stopped.

use super::font8x16::{GLYPH_HEIGHT, GLYPH_WIDTH};
use super::gop::{self, Framebuffer};
use super::serial;
use crate::arch::x86_64::{percpu, time, RacyCell};
use crate::arch::CurrentArch;
use crate::sched::mutex::{KMutex, KMutexGuard};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use makepad_os_core::console_ring::{acquire_fatal_sink, FatalConsoleState, LockFreeConsoleRing, CHUNK_RING_ONLY, CONSOLE_SLOT_BYTES};
use makepad_os_core::hal::Arch;
use makepad_os_core::lockdep::{self, rank};
use core::fmt;

/// The RAM ring keeps this much of the newest console text.
pub const RING_LEN: usize = 64 << 10;
/// One formatted line reaches the sinks in pieces of at most this many bytes.
pub const LINE_MAX: usize = CONSOLE_SLOT_BYTES;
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
        Self::with_colors(fb, fb.pack(208, 208, 208), fb.pack(0, 0, 0), fb.pack(64, 160, 255))
    }

    fn new_for_fatal(fb: Framebuffer) -> Option<Self> {
        Self::with_colors(fb, fb.pack(255, 255, 255), fb.pack(96, 0, 0), fb.pack(255, 208, 0))
    }

    fn with_colors(fb: Framebuffer, fg: u32, bg: u32, marker: u32) -> Option<Self> {
        let grid = ConsoleGrid::new(fb.width, fb.height)?;
        let mut screen = Self { fb, grid, owned: true, fg, bg, marker };
        screen.clear();
        Some(screen)
    }

    #[cfg(feature = "selftest")]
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
    #[cfg(feature = "selftest")]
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

static CONSOLE_RING: LockFreeConsoleRing = LockFreeConsoleRing::new();
static SERIAL_RING: LockFreeConsoleRing = LockFreeConsoleRing::new();
static SINKS: KMutex<(), { rank::KMUTEX_CONSOLE }> = KMutex::new(());
static CONSOLE: RacyCell<Console> = RacyCell::new(Console { ring: TextRing::new(), screen: None });

const FATAL_OWNER_NONE: u32 = u32::MAX;
const FATAL_OWNER_EARLY: u32 = u32::MAX - 1;
const FATAL_LOCK_TIMEOUT_NS: u64 = 100_000_000;
const FATAL_LOCK_MAX_SPINS: usize = 10_000_000;
static FATAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static FATAL_OWNER: AtomicU32 = AtomicU32::new(FATAL_OWNER_NONE);
static FATAL_HAS_CONSOLE: AtomicBool = AtomicBool::new(false);
static FATAL_SCREEN: RacyCell<Option<Screen>> = RacyCell::new(None);
static FATAL_SCREEN_READY: AtomicBool = AtomicBool::new(false);
static FATAL_WRITE_ACTIVE: AtomicBool = AtomicBool::new(false);
const FATAL: FatalConsoleState<'static> = FatalConsoleState {
    active: &FATAL_ACTIVE, owner: &FATAL_OWNER, has_console: &FATAL_HAS_CONSOLE,
    screen_ready: &FATAL_SCREEN_READY, writing: &FATAL_WRITE_ACTIVE,
};

fn drain_pending_under_sinks(_guard: &KMutexGuard<'_, (), { rank::KMUTEX_CONSOLE }>) {
    let console = unsafe { &mut *CONSOLE.get() };
    let mut scratch = [0; LINE_MAX];
    while !FATAL_ACTIVE.load(Ordering::Acquire) {
        let Some((len, flags)) = CONSOLE_RING.try_pop_chunk(&mut scratch) else { break };
        let bytes = &scratch[..len];
        let ring_only = flags & CHUNK_RING_ONLY != 0;
        if !ring_only { SERIAL_RING.push_chunk(bytes); }
        console.ring.push(bytes);
        if !ring_only && !FATAL_ACTIVE.load(Ordering::Acquire) {
            if let Some(screen) = &mut console.screen { screen.write(bytes); }
        }
    }
}

// The selftest times the short operations which mask IRQs. Sampling them under
// one outer IRQ token keeps preemption out of the elapsed TSC interval.
#[cfg(feature = "selftest")]
static IRQ_PROBE_CORE: AtomicU32 = AtomicU32::new(u32::MAX);
#[cfg(feature = "selftest")]
static MAX_IRQ_TICKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[inline(always)]
fn irq_section<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(feature = "selftest")]
    {
        let target = IRQ_PROBE_CORE.load(Ordering::Relaxed);
        if target != u32::MAX && percpu::core_id_checked() == Some(target) {
            let saved = CurrentArch::disable_irqs();
            let start = CurrentArch::read_timestamp_ticks();
            let result = f();
            let elapsed = CurrentArch::read_timestamp_ticks().wrapping_sub(start);
            MAX_IRQ_TICKS.fetch_max(elapsed, Ordering::Relaxed);
            CurrentArch::restore_irqs(saved);
            return result;
        }
    }
    f()
}

#[cfg(feature = "selftest")]
pub fn measure_print_irq_off_ns(f: impl FnOnce()) -> u64 {
    MAX_IRQ_TICKS.store(0, Ordering::Relaxed);
    IRQ_PROBE_CORE.store(percpu::core_id(), Ordering::Release);
    f();
    IRQ_PROBE_CORE.store(u32::MAX, Ordering::Release);
    time::ticks_to_ns(MAX_IRQ_TICKS.load(Ordering::Relaxed))
}

pub fn print(args: fmt::Arguments<'_>) {
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    CONSOLE_RING.print(args);
    if irq_section(lockdep::can_drain_console_now::<CurrentArch>) {
        try_drain_serial(64);
    }
}

pub fn try_drain_serial(max_bytes: usize) {
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    // Legacy callers may mask IRQs directly without a lockdep entry. Once GOP is
    // available, leave their chunks queued until a caller with IRQs enabled drains.
    let can_paint = crate::arch::x86_64::rflags() & crate::arch::x86_64::RFLAGS_IF != 0 || gop::framebuffer().is_none();
    if can_paint && irq_section(|| lockdep::can_acquire_mutex_now::<CurrentArch>(rank::KMUTEX_CONSOLE)) {
        if let Some(guard) = irq_section(|| SINKS.try_lock()) {
            drain_pending_under_sinks(&guard);
        }
    }
    if irq_section(lockdep::can_drain_console_now::<CurrentArch>) {
        SERIAL_RING.try_drain(max_bytes, |b| irq_section(|| serial::try_write_text_nonblocking(b)));
    }
}

pub fn flush_serial_bounded(max_ns: u64) {
    let start = time::monotonic_ns();
    loop {
        try_drain_serial(256);
        if (CONSOLE_RING.is_empty() && SERIAL_RING.is_empty()) || FATAL_ACTIVE.load(Ordering::Acquire)
            || time::tsc_khz() == 0 || time::monotonic_ns().saturating_sub(start) >= max_ns {
            return;
        }
        CurrentArch::pause();
    }
}

pub fn attach_framebuffer() {
    let guard = SINKS.lock();
    drain_pending_under_sinks(&guard);
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    let Some(mut screen) = gop::framebuffer().and_then(Screen::new) else { return };
    let console = unsafe { &mut *CONSOLE.get() };
    let (older, newer) = console.ring.text();
    screen.write(older);
    screen.write(newer);
    console.screen = Some(screen);
}

pub fn release_framebuffer() {
    let guard = SINKS.lock();
    drain_pending_under_sinks(&guard);
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    if let Some(screen) = unsafe { &mut (*CONSOLE.get()).screen } {
        screen.release();
    }
}

pub fn with_ring<R>(f: impl FnOnce(&[u8], &[u8]) -> R) -> R {
    let guard = SINKS.lock();
    drain_pending_under_sinks(&guard);
    let (older, newer) = unsafe { &*CONSOLE.get() }.ring.text();
    f(older, newer)
}

#[cfg(feature = "selftest")]
pub fn ring_written() -> u64 {
    let guard = SINKS.lock();
    drain_pending_under_sinks(&guard);
    unsafe { &*CONSOLE.get() }.ring.written()
}

#[cfg(feature = "selftest")]
pub fn fatal_active() -> bool { FATAL_ACTIVE.load(Ordering::Acquire) }

fn fatal_caller_id() -> u32 {
    percpu::core_id_checked().unwrap_or(FATAL_OWNER_EARLY)
}

fn acquire_sinks_for_fatal() -> bool {
    let timed = time::tsc_khz() != 0;
    let start = time::monotonic_ns();
    let mut spins = 0;
    acquire_fatal_sink(|| SINKS.try_acquire_fatal(), || SINKS.rank_held_on_current_cpu(), || {
        if timed {
            if time::monotonic_ns().saturating_sub(start) >= FATAL_LOCK_TIMEOUT_NS { return false; }
        } else if spins == FATAL_LOCK_MAX_SPINS {
            return false;
        }
        spins += 1;
        crate::mm::vmm::service_shootdown_if_pending();
        CurrentArch::pause();
        true
    })
}

pub fn fatal_begin() {
    FATAL.begin(fatal_caller_id, acquire_sinks_for_fatal, || {
        let Some(screen) = gop::framebuffer().and_then(Screen::new_for_fatal) else { return false };
        // Only the terminal owner initialises this cell, before publishing ready.
        unsafe { *FATAL_SCREEN.get() = Some(screen) };
        true
    });
}

pub fn fatal_write(text: &str, on_screen: bool) {
    if text.is_empty() { return; }
    let bytes = text.as_bytes();
    FATAL.write(fatal_caller_id, on_screen,
        || { CONSOLE_RING.push_chunk_with_flags(bytes, CHUNK_RING_ONLY); },
        // The terminal owner holds a permanent SINKS lease and excludes re-entry.
        || unsafe { (*CONSOLE.get()).ring.push(bytes) },
        || { if let Some(screen) = unsafe { &mut *FATAL_SCREEN.get() } { screen.write(bytes); } },
    );
}

#[cfg(not(feature = "selftest"))]
pub fn fatal_hold() {
    if FATAL_SCREEN_READY.load(Ordering::Acquire) && crate::arch::x86_64::cpuid(1, 0).2 & (1 << 31) == 0 {
        time::delay_us(FATAL_HOLD_US);
    }
}

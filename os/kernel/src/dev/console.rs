//! The kernel console: every line `kprintln!` formats goes to the serial line, to a RAM ring
//! and, until the image takes the screen, to the boot framebuffer.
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
const FATAL_HOLD_US: u64 = 20_000_000;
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
    cursor_x: u32,
    line_height: u32,
}

impl ConsoleGrid {
    /// The grid of a `width` x `height` pixel surface; `None` when it has no room for one
    /// text row and its marker row.
    pub fn new(width: u32, height: u32) -> Option<Self> {
        // Keep a useful page of status on firmware modes and scale to the four
        // native atlas sizes. Tiny surfaces retain the fixed emergency font.
        let scale = (height / 320).min(width / 400).clamp(1, 4);
        let line_height = GLYPH_HEIGHT as u32 * scale;
        let (cols, rows) = (width / (GLYPH_WIDTH as u32 * scale), height / line_height);
        (cols >= 1 && rows >= 2).then_some(Self { cols, rows, cursor_row: 0, cursor_x: 0, line_height })
    }

    /// The row after the cursor's, which carries the marker bar: row 0 after the last row.
    pub fn marker_row(&self) -> u32 {
        (self.cursor_row + 1) % self.rows
    }

    /// Moves the cursor to the start of the next row, wrapping to row 0 after the last.
    fn next_row(&mut self) {
        self.cursor_row = self.marker_row();
        self.cursor_x = 0;
    }
}

/// The console's text on a framebuffer.
pub struct Screen {
    fb: Framebuffer,
    grid: ConsoleGrid,
    header: u32,
    usb_fault: bool,
    owned: bool,
    ink: [u32; 16],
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
        let mut screen = Self { fb, grid, header: 0, usb_fault: false, owned: true, fg, bg, marker, ink: Framebuffer::ink(fg, bg) };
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

    fn draw_marker(&self) {
        let h = self.grid.line_height;
        let y = self.header + self.grid.marker_row() * h;
        self.fb.fill_rect(0, y, self.fb.width, h, self.bg);
        self.fb.fill_rect(0, y + (h - MARKER_HEIGHT) / 2, self.fb.width, MARKER_HEIGHT, self.marker);
    }

    fn clear(&mut self) {
        self.fb.fill_rect(0, 0, self.fb.width, self.fb.height, self.bg);
        self.grid.cursor_row = 0;
        self.grid.cursor_x = 0;
        self.draw_marker();
    }

    /// Opens the next row: the row entered held only the marker bar, which goes; the row
    /// after it is cleared and gets the bar.
    fn open_next_row(&mut self) {
        self.grid.next_row();
        let h = self.grid.line_height;
        let y = self.header + self.grid.cursor_row * h;
        self.fb.fill_rect(0, y + (h - MARKER_HEIGHT) / 2, self.fb.width, MARKER_HEIGHT, self.bg);
        self.draw_marker();
    }

    fn reserve_status(&mut self) {
        const ROWS: u32 = 8;
        if self.grid.rows >= 2 * ROWS && self.fb.width >= 640 {
            self.header = ROWS * self.grid.line_height;
            self.grid.rows -= ROWS;
            self.clear();
        }
    }

    // Keep recovery evidence visible across a burst of later device notices.
    // The RAM and serial streams retain the original chronological messages.
    fn status(&mut self, line: &[u8]) {
        let row = if line.starts_with(b"[r8125] link ") { 0 }
            else if line.starts_with(b"[r8125] PHY ") { 1 }
            else if line.starts_with(b"[r8125] RX ") || line.starts_with(b"[r8125] PCI devices") { 2 }
            else if line.starts_with(b"[r8125] MAC ") || line.starts_with(b"[r8125]") && line.windows(6).any(|s| s == b"failed") { 3 }
            else if line.starts_with(b"[r8125] not started") || line.starts_with(b"[dev] an IOMMU") { 4 }
            else if line.starts_with(b"[net-safe]") { 5 }
            else if line.starts_with(b"[maintenance] NIC ") { 6 }
            else if !self.usb_fault && line.starts_with(b"[xhci]") && line.windows(6).any(|s| s == b"failed" || s == b" reset" || s == b" gone\n") {
                self.usb_fault = true;
                7
            } else { return };
        let h = self.grid.line_height;
        let y = row * h;
        let bg = self.fb.pack(16, 23, 25);
        let ink = Framebuffer::ink(if matches!(row, 3 | 4 | 7) { self.fb.pack(255, 166, 112) } else { self.fb.pack(130, 224, 214) }, bg);
        self.fb.fill_rect(0, y, self.fb.width, h, bg);
        let mut x = 0;
        for &ch in line.iter().take_while(|&&ch| ch != b'\n') {
            let letter = gop::Letter::new(ch, h);
            if x + letter.advance + 4 > self.fb.width { break; }
            self.fb.draw_letter(x, y, &letter, &ink);
            x += letter.advance;
        }
    }

    /// Draws text at the cursor. Nothing once the screen was given away.
    pub fn write(&mut self, bytes: &[u8]) {
        if !self.owned {
            return;
        }
        if self.header != 0 { self.status(bytes); }
        for &byte in bytes {
            match byte {
                b'\n' => self.open_next_row(),
                b'\r' => {}
                _ if self.fb.width < 320 || self.fb.height < 200 => {
                    if self.grid.cursor_x + GLYPH_WIDTH as u32 > self.fb.width {
                        self.open_next_row();
                    }
                    self.fb.draw_glyph(self.grid.cursor_x, self.grid.cursor_row * self.grid.line_height, byte, self.fg, self.bg);
                    self.grid.cursor_x += GLYPH_WIDTH as u32;
                }
                _ => {
                    let letter = gop::Letter::new(byte, self.grid.line_height);
                    if self.grid.cursor_x + letter.advance + 4 > self.fb.width {
                        self.open_next_row();
                    }
                    self.fb.draw_letter(self.grid.cursor_x, self.header + self.grid.cursor_row * self.grid.line_height, &letter, &self.ink);
                    self.grid.cursor_x += letter.advance;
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
        self.ink = Framebuffer::ink(self.fg, self.bg);
        self.marker = self.fb.pack(255, 208, 0);
        self.clear();
    }
}

static CONSOLE_RING: LockFreeConsoleRing = LockFreeConsoleRing::new();
static SERIAL_RING: LockFreeConsoleRing = LockFreeConsoleRing::new();
static SINKS: KMutex<(), { rank::KMUTEX_CONSOLE }> = KMutex::new(());
/// The text so far, under `SINKS`. All zeros at the start, so it is in `.bss`; `SCREEN` is not.
static RING: RacyCell<TextRing<RING_LEN>> = RacyCell::new(TextRing::new());
/// The screen that shows it, under `SINKS`.
static SCREEN: RacyCell<Option<Screen>> = RacyCell::new(None);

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
    let (ring, screen) = unsafe { (&mut *RING.get(), &mut *SCREEN.get()) };
    let mut scratch = [0; LINE_MAX];
    while !FATAL_ACTIVE.load(Ordering::Acquire) {
        let Some((len, flags)) = CONSOLE_RING.try_pop_chunk(&mut scratch) else { break };
        let bytes = &scratch[..len];
        let ring_only = flags & CHUNK_RING_ONLY != 0;
        if !ring_only { SERIAL_RING.push_chunk(bytes); }
        ring.push(bytes);
        if !ring_only && !FATAL_ACTIVE.load(Ordering::Acquire) {
            if let Some(screen) = screen { screen.write(bytes); }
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

/// Boot diagnostics that must leave the firmware framebuffer untouched.
#[cfg(any(feature = "gb202-host-rehearsal", feature = "gb202-fsp-probe"))]
pub(super) fn ring_only(text: &str) {
    CONSOLE_RING.push_chunk_with_flags(text.as_bytes(), CHUNK_RING_ONLY);
}

#[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "every pass sends at least one of the `max_bytes` or stops"))]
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
        let mut drained = 0;
        while drained < max_bytes {
            let chunk = (max_bytes - drained).min(serial::TX_BURST_BYTES);
            let sent = SERIAL_RING.try_drain(chunk, |b| irq_section(|| serial::try_write_text_nonblocking(b)));
            if sent == 0 { break; }
            drained += sent;
        }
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
    if crate::boot_info().net.watchdog_secs() != 0 {
        screen.reserve_status();
    }
    let (older, newer) = unsafe { &*RING.get() }.text();
    screen.write(older);
    screen.write(newer);
    unsafe { *SCREEN.get() = Some(screen) };
}

pub fn release_framebuffer() {
    let guard = SINKS.lock();
    drain_pending_under_sinks(&guard);
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    if let Some(screen) = unsafe { &mut *SCREEN.get() } {
        screen.release();
    }
}

pub fn with_ring<R>(f: impl FnOnce(&[u8], &[u8]) -> R) -> R {
    if FATAL_ACTIVE.load(Ordering::Acquire) {
        return f(b"[console] fatal active; read pstore for crash record\n", &[]);
    }
    let guard = SINKS.lock();
    drain_pending_under_sinks(&guard);
    let (older, newer) = unsafe { &*RING.get() }.text();
    f(older, newer)
}

#[cfg(feature = "selftest")]
pub fn ring_written() -> u64 {
    let guard = SINKS.lock();
    drain_pending_under_sinks(&guard);
    unsafe { &*RING.get() }.written()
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
    let acquire = || {
        if !acquire_sinks_for_fatal() {
            return false;
        }
        // Lines published before the fatal that no sink holder drained yet go into the ring
        // ahead of the fatal text; other writers stop publishing once the fatal is active.
        // SAFETY: the terminal owner now holds a permanent SINKS lease.
        let ring = unsafe { &mut *RING.get() };
        let mut scratch = [0; LINE_MAX];
        while let Some((len, _)) = CONSOLE_RING.try_pop_chunk(&mut scratch) {
            ring.push(&scratch[..len]);
        }
        true
    };
    FATAL.begin(fatal_caller_id, acquire, || {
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
        || unsafe { (*RING.get()).push(bytes) },
        || { if let Some(screen) = unsafe { &mut *FATAL_SCREEN.get() } { screen.write(bytes); } },
    );
}

/// The RAM ring's text `(older, newer)` for the fatal path that owns the console; `None` for
/// any other caller, or when that path could not take the console.
pub fn fatal_ring_text<R>(f: impl FnOnce(&[u8], &[u8]) -> R) -> Option<R> {
    let owner = FATAL_ACTIVE.load(Ordering::Acquire) && FATAL_OWNER.load(Ordering::Acquire) == fatal_caller_id()
        && FATAL_HAS_CONSOLE.load(Ordering::Acquire);
    // SAFETY: only the terminal owner writes the ring now (`fatal_write`), and it is the caller.
    owner.then(|| {
        let (older, newer) = unsafe { &*RING.get() }.text();
        f(older, newer)
    })
}

#[cfg(not(feature = "selftest"))]
pub fn fatal_hold() {
    if crate::arch::x86_64::cpuid(1, 0).2 & (1 << 31) == 0 {
        if time::tsc_khz() != 0 {
            time::delay_us(FATAL_HOLD_US);
        } else {
            // Before timer calibration use the platform's fallback TSC rate
            // so that the first fault remains readable across an automatic reset.
            let start = crate::arch::x86_64::rdtsc();
            while crate::arch::x86_64::rdtsc().wrapping_sub(start) < 2400 * FATAL_HOLD_US {
                core::hint::spin_loop();
            }
        }
    }
}

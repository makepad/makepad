//! Early console on the DesignWare 8250 APB UART (`UART2` at `0xff1a_0000` on the DHO900: 32-bit
//! register stride, as the device tree's `reg-shift = <2>` says), with a RAM ring of everything
//! printed; and the board's immediate fan-safety switch.
//!
//! The loader leaves the UART at the console's rate (115200 8N1), so no divisor is touched.

use super::{mmu, pstore_console};
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use makepad_os_core::{console_ring::{try_tx_text, LockFreeConsoleRing}, lockdep};

pub const UART2_PA: u64 = 0xFF1A_0000;
const THR: u64 = 0x00;
const LSR: u64 = 0x14;
const LSR_THRE: u32 = 1 << 5;
/// How long a byte may wait for the transmitter (about 10 ms at 115200 baud is 100 bytes).
const THRE_SPINS: u32 = 200_000;

/// The DHO900's fan: `GPIO4_A5`, active high.
pub const GPIO4_PA: u64 = 0xFF79_0000;
pub const FAN_BIT: u32 = 1 << 5;
const GPIO_SWPORTA_DR: u64 = 0x00;
const GPIO_SWPORTA_DDR: u64 = 0x04;

static UART_VA: AtomicU64 = AtomicU64::new(0);
static CONSOLE_RING: LockFreeConsoleRing = LockFreeConsoleRing::new();
static UART_TX_RING: LockFreeConsoleRing = LockFreeConsoleRing::new();
static FATAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PENDING_LF: AtomicBool = AtomicBool::new(false);
const USR: u64 = 0x7c;
const USR_TFNF: u32 = 1 << 1;
static DROPPED: AtomicU64 = AtomicU64::new(0);

fn rd(va: u64, off: u64) -> u32 {
    // SAFETY: `va` is the mapped register block.
    unsafe { ((va + off) as *const u32).read_volatile() }
}
fn wr(va: u64, off: u64, v: u32) {
    // SAFETY: as above.
    unsafe { ((va + off) as *mut u32).write_volatile(v) }
}

/// Turns the cooling fan on: data bit latched high, then the pin made an output. Needs only
/// the device window; GPIO4's clock runs from reset and the pin's mux resets to GPIO.
pub fn fan_on_early() {
    let va = mmu::mmio_va(GPIO4_PA);
    wr(va, GPIO_SWPORTA_DR, rd(va, GPIO_SWPORTA_DR) | FAN_BIT);
    wr(va, GPIO_SWPORTA_DDR, rd(va, GPIO_SWPORTA_DDR) | FAN_BIT);
}

pub fn fan_is_on() -> bool {
    let va = mmu::mmio_va(GPIO4_PA);
    rd(va, GPIO_SWPORTA_DR) & FAN_BIT != 0 && rd(va, GPIO_SWPORTA_DDR) & FAN_BIT != 0
}

pub fn init(uart_pa: u64) {
    UART_VA.store(mmu::mmio_va(uart_pa), Ordering::Release);
}

fn putc_fatal(b: u8) {
    let va = UART_VA.load(Ordering::Acquire);
    if va == 0 {
        return;
    }
    let mut spins = 0;
    while rd(va, LSR) & LSR_THRE == 0 {
        spins += 1;
        if spins > THRE_SPINS {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        core::hint::spin_loop();
    }
    wr(va, THR, u32::from(b));
}

struct Raw;

impl Write for Raw {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        pstore_console::append_fatal_bytes(s.as_bytes());
        for &b in s.as_bytes() {
            if b == b'\n' {
                putc_fatal(b'\r');
            }
            putc_fatal(b);
        }
        Ok(())
    }
}

fn try_tx_uart_nonblocking(bytes: &[u8]) -> usize {
    let va = UART_VA.load(Ordering::Acquire);
    if va == 0 { return bytes.len(); }
    let mut room = 0;
    try_tx_text(bytes, &PENDING_LF, |byte| {
        if FATAL_ACTIVE.load(Ordering::Acquire) { return false; }
        if room == 0 {
            let usr = rd(va, USR);
            if usr & USR_TFNF != 0 { room = 1; }
            else if usr == 0 && rd(va, LSR) & LSR_THRE != 0 { room = 16; }
            else { return false; }
        }
        wr(va, THR, u32::from(byte));
        room -= 1;
        true
    })
}

pub fn try_drain(max_uart_bytes: usize) {
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    CONSOLE_RING.try_drain(4096, |chunk| {
        if FATAL_ACTIVE.load(Ordering::Acquire) { return 0; }
        pstore_console::append(chunk, false);
        UART_TX_RING.push_chunk(chunk);
        chunk.len()
    });
    if max_uart_bytes != 0 { UART_TX_RING.try_drain(max_uart_bytes, try_tx_uart_nonblocking); }
}

fn drain_after_print() {
    if lockdep::can_drain_console_now::<super::Arm64>() && super::sched_arm64::thread_is_rt() == 0 {
        try_drain(64);
    }
}

pub fn print(args: fmt::Arguments) {
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    CONSOLE_RING.print(args);
    drain_after_print();
}

pub fn write_bytes(bytes: &[u8]) {
    if FATAL_ACTIVE.load(Ordering::Acquire) { return; }
    CONSOLE_RING.push_chunk(bytes);
    drain_after_print();
}

pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed) + CONSOLE_RING.dropped_bytes() + UART_TX_RING.dropped_bytes()
}

/// The end of the line: interrupts off, the report written without the console lock (its
/// holder may be what failed), then this core stops. The fan stays on.
pub fn fatal(write: impl FnOnce(&mut dyn Write)) -> ! {
    // SAFETY: masking interrupts on this core.
    unsafe { core::arch::asm!("msr daifset, #0xf", options(nomem, nostack)) };
    FATAL_ACTIVE.store(true, Ordering::Release);
    if pstore_console::begin_fatal(super::core_index() as u32) {
        write(&mut Raw);
        pstore_console::finish_fatal();
    }
    loop {
        if super::psci::kexec_park_requested() {
            super::psci::park_if_requested();
        }
        // SAFETY: waiting for an event (including a kexec park SEV from core 0).
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}

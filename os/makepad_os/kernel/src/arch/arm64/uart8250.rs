//! Early console on the DesignWare 8250 APB UART (`UART2` at `0xff1a_0000` on the DHO900: 32-bit
//! register stride, as the device tree's `reg-shift = <2>` says), with a RAM ring of everything
//! printed; and the board's immediate fan-safety switch.
//!
//! The loader leaves the UART at the console's rate (115200 8N1), so no divisor is touched.

use super::{mmu, pstore_console};
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::sync::TicketSpinLock;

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
static LOCK: TicketSpinLock<()> = TicketSpinLock::new(());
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

fn putc(b: u8) {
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

struct Raw { fatal: bool }

impl Write for Raw {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        pstore_console::append(s.as_bytes(), self.fatal);
        for &b in s.as_bytes() {
            if b == b'\n' {
                putc(b'\r');
            }
            putc(b);
        }
        Ok(())
    }
}

/// One whole line, never interleaved with another core's.
pub fn print(args: fmt::Arguments) {
    let _g = LOCK.lock();
    let _ = Raw { fatal: false }.write_fmt(args);
}

/// Raw bytes from the JIT image (`console_write`).
pub fn write_bytes(bytes: &[u8]) {
    let _g = LOCK.lock();
    let _ = Raw { fatal: false }.write_str(core::str::from_utf8(bytes).unwrap_or("<non-UTF-8 console bytes>\n"));
}

/// Bytes the transmitter never took.
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// The end of the line: interrupts off, the report written without the console lock (its
/// holder may be what failed), then this core stops. The fan stays on.
pub fn fatal(write: impl FnOnce(&mut dyn Write)) -> ! {
    // SAFETY: masking interrupts on this core.
    unsafe { core::arch::asm!("msr daifset, #0xf", options(nomem, nostack)) };
    write(&mut Raw { fatal: true });
    pstore_console::finish_fault();
    loop {
        if super::psci::kexec_park_requested() {
            super::psci::park_if_requested();
        }
        // SAFETY: waiting for an event (including a kexec park SEV from core 0).
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}

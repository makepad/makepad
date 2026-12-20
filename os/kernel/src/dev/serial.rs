//! COM1 (0x3F8), 115200 8N1, polled in both directions. Text goes out with CR LF line ends;
//! binary frames (OTA acks) go out untouched.
//!
//! Nothing here can hold the kernel up. A machine without a UART (every read of its ports
//! floats to 0xFF) is found once at `init` and its ports are never touched again. A
//! transmitter that stops draining costs one bounded wait; from then on each byte costs one
//! status read and is dropped (and counted) until the transmitter drains again.

use crate::arch::x86_64::{cpuid, inb, outb, time, RankedKLock};
use crate::sched::mutex::KMutex;
use crate::mm::vmm;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::console_ring::try_tx_text;
use makepad_os_core::hal::PageFlags;
use makepad_os_core::lockdep::rank;
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::sync::LOCK_FLAG_NO_ALLOC;

const COM1: u16 = 0x3F8;
/// AMD FCH (Ryzen Embedded / Zen) DesignWare 8250 MMIO UART physical bases (4 KiB, 32-bit stride 4).
pub const AMD_FCH_UART0_PHYS: u64 = 0xFEDC_9000;
pub const AMD_FCH_UART1_PHYS: u64 = 0xFEDC_A000;
const DW_UART_CPR_OFF: u64 = 0xF4;
/// 48 MHz FCH UART reference clock -> 48_000_000 / (16 * 115200) = 26.04 -> divisor 26.
const AMD_FCH_DIVISOR_115200: u8 = 26;
const REG_DATA: u16 = 0;
const REG_IER: u16 = 1;
const REG_FCR: u16 = 2;
const REG_LCR: u16 = 3;
const REG_MCR: u16 = 4;
const REG_LSR: u16 = 5;
const REG_SCRATCH: u16 = 7;
const LSR_DATA_READY: u8 = 0x01;
const LSR_THR_EMPTY: u8 = 0x20;

/// Status reads one byte may wait for the transmitter before it is called stalled. At
/// 115200 baud a byte leaves in 87 us, far inside this many port reads on any machine.
pub const TX_SPIN_LIMIT: u32 = 20_000;
/// Maximum wire bytes pushed under one IRQ-off UART burst. Capping below the 16-byte FIFO
/// bounds port-I/O IRQ-off latency on both LPC ISA hardware and virtualized UARTs while still
/// saturating 115200 baud between drain calls.
pub const TX_BURST_BYTES: usize = 4;

/// I/O ports, so the UART logic runs on the machine's ports and on a self-test's fake alike.
pub trait PortIo {
    fn read(&self, port: u16) -> u8;
    fn write(&self, port: u16, value: u8);
    fn write_fifo(&self, port: u16, bytes: &[u8]) {
        for &byte in bytes {
            self.write(port, byte);
        }
    }
}

/// The machine's own I/O ports.
pub struct Ports;

impl PortIo for Ports {
    fn read(&self, port: u16) -> u8 {
        inb(port)
    }
    fn write(&self, port: u16, value: u8) {
        outb(port, value)
    }
    fn write_fifo(&self, port: u16, bytes: &[u8]) {
        // SAFETY: the 16550 has room for this burst. The direction flag is clear per
        // the kernel ABI. RSI walks the live slice once, RCX counts wire bytes.
        // A single string I/O avoids one VM exit per byte under the IRQ lock.
        unsafe {
            core::arch::asm!("rep outsb", in("dx") port,
                inout("rsi") bytes.as_ptr() => _, inout("rcx") bytes.len() => _,
                options(nostack, preserves_flags));
        }
    }
}

/// One 16550 and what is known about it.
pub struct Uart {
    base: u16,
    present: AtomicBool,
    tx_stalled: AtomicBool,
    dropped: AtomicU32,
}

impl Uart {
    pub const fn new(base: u16) -> Self {
        Self { base, present: AtomicBool::new(false), tx_stalled: AtomicBool::new(false), dropped: AtomicU32::new(0) }
    }

    /// Looks for the UART and sets it up. A line status of 0xFF, or a scratch register that
    /// does not hold what was written to it, means nothing is there: no port is written again.
    pub fn init(&self, io: &impl PortIo) -> bool {
        let scratch_holds = |value: u8| {
            io.write(self.base + REG_SCRATCH, value);
            io.read(self.base + REG_SCRATCH) == value
        };
        let present = io.read(self.base + REG_LSR) != 0xFF && scratch_holds(0x5A) && scratch_holds(0xA5);
        self.tx_stalled.store(false, Ordering::Relaxed);
        self.present.store(present, Ordering::Release);
        if present {
            io.write(self.base + REG_IER, 0x00); // polled: no interrupts
            io.write(self.base + REG_LCR, 0x80); // DLAB
            io.write(self.base + REG_DATA, 0x01); // divisor 1 = 115200 baud
            io.write(self.base + REG_IER, 0x00);
            io.write(self.base + REG_LCR, 0x03); // 8N1
            io.write(self.base + REG_FCR, 0xC7); // FIFOs on and cleared
            io.write(self.base + REG_MCR, 0x0B); // DTR | RTS | OUT2: the far end may send
        }
        present
    }

    pub fn present(&self) -> bool {
        self.present.load(Ordering::Acquire)
    }

    /// Bytes not sent because the transmitter did not drain.
    pub fn dropped(&self) -> u32 {
        self.dropped.load(Ordering::Relaxed)
    }

    #[cfg(feature = "selftest")]
    pub fn tx_stalled(&self) -> bool {
        self.tx_stalled.load(Ordering::Relaxed)
    }

    /// Sends one byte, or drops it: at most `TX_SPIN_LIMIT` status reads the first time the
    /// transmitter does not drain, one per byte while it stays that way, none without a UART.
    pub fn put(&self, io: &impl PortIo, byte: u8) {
        if !self.present() {
            return;
        }
        let ready = || io.read(self.base + REG_LSR) & LSR_THR_EMPTY != 0;
        if self.tx_stalled.load(Ordering::Relaxed) {
            if !ready() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            self.tx_stalled.store(false, Ordering::Relaxed);
        } else {
            // The read budget also applies before TSC calibration. A stalled
            // transmitter cannot monopolize an IRQ-off fatal or shutdown path.
            if poll_bounded(
                time::monotonic_ns, 100_000_000, TX_SPIN_LIMIT, || Ok(ready().then_some(())),
                || {
                    vmm::service_shootdown();
                    core::hint::spin_loop();
                },
            ).is_err() {
                self.tx_stalled.store(true, Ordering::Relaxed);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        io.write(self.base + REG_DATA, byte);
    }

    /// Text: a line feed goes out as CR LF.
    pub fn put_text(&self, io: &impl PortIo, text: &[u8]) {
        for &byte in text {
            if byte == b'\n' {
                self.put(io, b'\r');
            }
            self.put(io, byte);
        }
    }

    /// One empty FIFO accepts up to `TX_BURST_BYTES` wire bytes per IRQ-off burst,
    /// including CR/LF expansion.
    fn try_put_burst(&self, io: &impl PortIo, bytes: &[u8]) -> usize {
        if io.read(self.base + REG_LSR) & LSR_THR_EMPTY == 0 {
            return 0;
        }
        let mut fifo = [0; TX_BURST_BYTES];
        let mut len = 0;
        let consumed = try_tx_text(bytes, &PENDING_LF, |byte| {
            if len == fifo.len() { return false; }
            fifo[len] = byte;
            len += 1;
            true
        });
        io.write_fifo(self.base + REG_DATA, &fifo[..len]);
        consumed
    }

    /// False without a UART: a floating port reads 0xFF, which would look like data forever.
    pub fn has_rx_byte(&self, io: &impl PortIo) -> bool {
        self.present() && io.read(self.base + REG_LSR) & LSR_DATA_READY != 0
    }
}

static UART: Uart = Uart::new(COM1);
/// AMD FCH MMIO DesignWare 8250 fallback (used when LPC COM1 0x3F8 is absent on AMD boards).
static FCH_UART: Uart = Uart::new(0);
static FCH_UART_VA: AtomicU64 = AtomicU64::new(0);
/// Text writers try the line for one burst. Frame writers reserve the line
/// between bursts, leaving interrupts enabled while waiting for the UART.
static LINE: RankedKLock<bool, { rank::UART_HW }, LOCK_FLAG_NO_ALLOC> = RankedKLock::new(false);
static FRAME: KMutex<(), { rank::KMUTEX_CONSOLE }> = KMutex::new(());
static PENDING_LF: AtomicBool = AtomicBool::new(false);

/// 32-bit stride-4 MMIO view of an AMD FCH DesignWare 8250 UART.
struct FchMmioPorts {
    base_va: u64,
}

impl PortIo for FchMmioPorts {
    fn read(&self, reg: u16) -> u8 {
        // SAFETY: `base_va` is a valid UC MMIO mapping of one 4 KiB AMD FCH UART window.
        unsafe { ((self.base_va + u64::from(reg) * 4) as *const u32).read_volatile() as u8 }
    }
    fn write(&self, reg: u16, value: u8) {
        // SAFETY: `base_va` is a valid UC MMIO mapping of one 4 KiB AMD FCH UART window.
        unsafe { ((self.base_va + u64::from(reg) * 4) as *mut u32).write_volatile(u32::from(value)) }
    }
}

fn is_amd_cpu() -> bool {
    let (_, ebx, ecx, edx) = cpuid(0, 0);
    ebx == u32::from_le_bytes(*b"Auth")
        && edx == u32::from_le_bytes(*b"enti")
        && ecx == u32::from_le_bytes(*b"cAMD")
}

fn is_hypervisor() -> bool {
    let (_, _, ecx, _) = cpuid(1, 0);
    ecx & (1 << 31) != 0
}

pub fn init() {
    UART.init(&Ports);
}

/// Probes AMD FCH MMIO UART0 (`0xFEDC_9000`) and UART1 (`0xFEDC_A000`) after `vmm::init` when
/// legacy LPC COM1 (`0x3F8`) is absent on bare-metal AMD silicon. Safe no-op on Intel,
/// hypervisor guests (QEMU/KVM on an AMD host), or when COM1 exists.
pub fn init_fch_mmio() -> bool {
    if UART.present() || !is_amd_cpu() || is_hypervisor() {
        return false;
    }
    for phys in [AMD_FCH_UART0_PHYS, AMD_FCH_UART1_PHYS] {
        let Ok(va) = vmm::map_mmio(phys, 4096, PageFlags::CACHE_UC) else {
            continue;
        };
        // DesignWare 8250 Component Parameter Register (`0xF4`) is non-zero and not 0xFFFF_FFFF
        // only when firmware un-gated the FCH UART block.
        let cpr = unsafe { ((va + DW_UART_CPR_OFF) as *const u32).read_volatile() };
        if cpr == 0 || cpr == u32::MAX {
            continue;
        }
        let io = FchMmioPorts { base_va: va };
        let lsr = io.read(REG_LSR);
        let scratch_ok = {
            let saved = io.read(REG_SCRATCH);
            io.write(REG_SCRATCH, 0x5A);
            let a = io.read(REG_SCRATCH) == 0x5A;
            io.write(REG_SCRATCH, 0xA5);
            let b = io.read(REG_SCRATCH) == 0xA5;
            io.write(REG_SCRATCH, saved);
            a && b
        };
        if lsr == 0xFF || !scratch_ok {
            continue;
        }
        io.write(REG_IER, 0x00); // polled: no interrupts
        // Preserve firmware's baud divisor if 8N1 is already configured; otherwise program 115200 @ 48 MHz.
        if (io.read(REG_LCR) & 0x03) != 0x03 {
            io.write(REG_LCR, 0x80);
            io.write(REG_DATA, AMD_FCH_DIVISOR_115200);
            io.write(REG_IER, 0x00);
        }
        io.write(REG_LCR, 0x03); // 8N1
        io.write(REG_FCR, 0xC7); // FIFOs on and cleared
        io.write(REG_MCR, 0x0B); // DTR | RTS | OUT2
        // Enable the FIFO for bursts, preserving any received firmware bytes.
        io.write(REG_FCR, 0x01);
        FCH_UART_VA.store(va, Ordering::Release);
        FCH_UART.tx_stalled.store(false, Ordering::Relaxed);
        FCH_UART.present.store(true, Ordering::Release);
        return true;
    }
    false
}

/// The kernel's UART: whether it exists, and what it dropped.
pub fn uart() -> &'static Uart {
    if UART.present() { &UART } else if FCH_UART.present() { &FCH_UART } else { &UART }
}

/// Writes without taking the line lock: for the fatal paths, which must get their text out
/// whatever state the rest of the kernel is in.
pub struct RawWriter;

impl fmt::Write for RawWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if UART.present() {
            UART.put_text(&Ports, s.as_bytes());
        } else {
            let va = FCH_UART_VA.load(Ordering::Acquire);
            if va != 0 {
                FCH_UART.put_text(&FchMmioPorts { base_va: va }, s.as_bytes());
            }
        }
        Ok(())
    }
}

/// Ship at most one FIFO without waiting behind a binary frame or a busy transmitter.
pub fn try_write_text_nonblocking(bytes: &[u8]) -> usize {
    let va = FCH_UART_VA.load(Ordering::Acquire);
    if !UART.present() && va == 0 { return bytes.len(); }
    let Some(frame_active) = LINE.try_lock() else { return 0 };
    if *frame_active { return 0; }
    if UART.present() {
        UART.try_put_burst(&Ports, bytes)
    } else {
        FCH_UART.try_put_burst(&FchMmioPorts { base_va: va }, bytes)
    }
}

/// Sends a binary frame as is.
pub fn write_frame(bytes: &[u8]) {
    let _frame = FRAME.lock();
    *LINE.lock() = true;
    if UART.present() {
        for &byte in bytes {
            UART.put(&Ports, byte);
        }
    } else {
        let va = FCH_UART_VA.load(Ordering::Acquire);
        if va != 0 {
            let io = FchMmioPorts { base_va: va };
            for &byte in bytes {
                FCH_UART.put(&io, byte);
            }
        }
    }
    *LINE.lock() = false;
}

pub fn has_rx_byte() -> bool {
    if UART.present() {
        UART.has_rx_byte(&Ports)
    } else {
        let va = FCH_UART_VA.load(Ordering::Acquire);
        va != 0 && FCH_UART.has_rx_byte(&FchMmioPorts { base_va: va })
    }
}

pub fn read_byte() -> u8 {
    if UART.present() {
        inb(COM1 + REG_DATA)
    } else {
        let va = FCH_UART_VA.load(Ordering::Acquire);
        if va != 0 {
            FchMmioPorts { base_va: va }.read(REG_DATA)
        } else {
            0
        }
    }
}

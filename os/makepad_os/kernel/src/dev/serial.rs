//! COM1 (0x3F8), 115200 8N1, polled in both directions. Text goes out with CR LF line ends;
//! binary frames (OTA acks) go out untouched.
//!
//! Nothing here can hold the kernel up. A machine without a UART (every read of its ports
//! floats to 0xFF) is found once at `init` and its ports are never touched again. A
//! transmitter that stops draining costs one bounded wait; from then on each byte costs one
//! status read and is dropped (and counted) until the transmitter drains again.

use crate::arch::x86_64::{inb, outb, KLock};
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const COM1: u16 = 0x3F8;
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

/// I/O ports, so the UART logic runs on the machine's ports and on a self-test's fake alike.
pub trait PortIo {
    fn read(&self, port: u16) -> u8;
    fn write(&self, port: u16, value: u8);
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
            let mut reads = 1;
            while !ready() {
                if reads >= TX_SPIN_LIMIT {
                    self.tx_stalled.store(true, Ordering::Relaxed);
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                reads += 1;
                core::hint::spin_loop();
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

    /// False without a UART: a floating port reads 0xFF, which would look like data forever.
    pub fn has_rx_byte(&self, io: &impl PortIo) -> bool {
        self.present() && io.read(self.base + REG_LSR) & LSR_DATA_READY != 0
    }
}

static UART: Uart = Uart::new(COM1);
/// Serialises whole frames and runs of text between cores.
static LINE: KLock<()> = KLock::new(());

pub fn init() {
    UART.init(&Ports);
}

/// The kernel's UART: whether it exists, and what it dropped.
pub fn uart() -> &'static Uart {
    &UART
}

/// Writes without taking the line lock: for the fatal paths, which must get their text out
/// whatever state the rest of the kernel is in.
pub struct RawWriter;

impl fmt::Write for RawWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        UART.put_text(&Ports, s.as_bytes());
        Ok(())
    }
}

/// Sends text; the console calls this with its own lock held.
pub fn write_text(text: &[u8]) {
    let _line = LINE.lock();
    UART.put_text(&Ports, text);
}

/// Sends a binary frame as is.
pub fn write_frame(bytes: &[u8]) {
    let _line = LINE.lock();
    for &byte in bytes {
        UART.put(&Ports, byte);
    }
}

pub fn has_rx_byte() -> bool {
    UART.has_rx_byte(&Ports)
}

pub fn read_byte() -> u8 {
    inb(COM1 + REG_DATA)
}

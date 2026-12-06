//! Polled S5L console. Firmware supplies the clock and baud divisor.
use core::fmt;
use makepad_os_core::dtb::DtbMemRegion;

const ULCON: u64 = 0x00;
const UCON: u64 = 0x04;
const UFCON: u64 = 0x08;
const UTRSTAT: u64 = 0x10;
const UFSTAT: u64 = 0x18;
const UTXH: u64 = 0x20;
const URXH: u64 = 0x24;

pub struct AppleUart {
    base: u64,
    fifo: bool,
}

impl AppleUart {
    /// The mapping must refer to an enabled S5L UART in Device memory.
    pub unsafe fn new(region: DtbMemRegion, map: impl FnOnce(DtbMemRegion) -> Option<u64>) -> Option<Self> {
        if region.base & 3 != 0 || region.size < URXH + 4 {
            return None;
        }
        let base = map(region)?;
        let mut port = Self { base, fifo: false };
        port.fifo = port.read(UFCON) & 1 != 0;
        // Eight bits, one stop bit, no parity. Select CPU TX/RX instead of DMA or off.
        port.write(ULCON, 3);
        port.write(UCON, (port.read(UCON) & !0xf) | 5);
        Some(port)
    }

    fn read(&self, reg: u64) -> u32 {
        unsafe { ((self.base + reg) as *const u32).read_volatile() }
    }
    fn write(&self, reg: u64, value: u32) {
        unsafe { ((self.base + reg) as *mut u32).write_volatile(value) }
    }
    pub fn try_read(&self) -> Option<u8> {
        let ready = if self.fifo {
            self.read(UFSTAT) & 0x10f != 0 // RX count or full
        } else {
            self.read(UTRSTAT) & 1 != 0
        };
        ready.then(|| self.read(URXH) as u8)
    }

    pub fn write_byte(&self, byte: u8) {
        while if self.fifo { self.read(UFSTAT) & (1 << 9) != 0 } else { self.read(UTRSTAT) & (1 << 1) == 0 } {
            core::hint::spin_loop();
        }
        self.write(UTXH, u32::from(byte))
    }
}

impl fmt::Write for AppleUart {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                self.write_byte(b'\r')
            }
            self.write_byte(b);
        }
        Ok(())
    }
}

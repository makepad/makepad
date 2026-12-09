//! Polled S5L console. Firmware supplies the clock and baud divisor.
use super::apple_boot::apple_hw::Regs;
use core::{cell::Cell, fmt};
use makepad_os_core::dtb::DtbMemRegion;

const ULCON: u32 = 0x00;
const UCON: u32 = 0x04;
const UFCON: u32 = 0x08;
const UTRSTAT: u32 = 0x10;
const UFSTAT: u32 = 0x18;
const UTXH: u32 = 0x20;
const URXH: u32 = 0x24;

const TX_SPIN_LIMIT: usize = 50_000;

pub struct AppleUart {
    regs: Regs,
    dead: Cell<bool>,
    fifo: bool,
}

impl AppleUart {
    pub fn new(region: DtbMemRegion) -> Option<Self> {
        if region.base & 3 != 0 || region.size < 0x40 { return None; }
        let regs = Regs::map(region.base, 0x40).ok()?;
        let ucon = regs.read(UCON).ok()?;
        let ufcon = regs.read(UFCON).ok()?;
        if ucon == u32::MAX || ufcon == u32::MAX || ucon & 0xf == 0 { return None; }
        regs.write(ULCON, 3).ok()?;
        regs.write(UCON, (ucon & !0xf) | 5).ok()?;
        Some(Self { regs, dead: Cell::new(false), fifo: ufcon & 1 != 0 })
    }

    fn read(&self, reg: u32) -> Option<u32> {
        self.regs.read(reg).inspect_err(|_| self.dead.set(true)).ok()
    }
    pub fn try_read(&self) -> Option<u8> {
        if self.dead.get() { return None; }
        let ready = if self.fifo { self.read(UFSTAT)? & 0x10f != 0 } else { self.read(UTRSTAT)? & 1 != 0 };
        if ready { Some(self.read(URXH)? as u8) } else { None }
    }

    pub fn write_byte(&self, byte: u8) {
        if self.dead.get() { return; }
        for _ in 0..TX_SPIN_LIMIT {
            let ready = if self.fifo { self.read(UFSTAT).map(|v| v & (1 << 9) == 0) } else { self.read(UTRSTAT).map(|v| v & 2 != 0) };
            match ready {
                Some(true) => {
                    if self.regs.write(UTXH, u32::from(byte)).is_err() { self.dead.set(true); }
                    return;
                }
                Some(false) => core::hint::spin_loop(),
                None => return,
            }
        }
        self.dead.set(true);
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

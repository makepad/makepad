//! The second-generation GPIO banks, rk3566.rk3566-soc-io-map "GPIO and pin routing". Each write
//! names its pin in the high half, so one pin changes without a read or a lock.
#![forbid(unsafe_code)]

use makepad_os_rk3399_soc::{mmio::MmioSpace, SocError, SocResult};

pub const BASES: [u64; 5] = [0xfdd6_0000, 0xfe74_0000, 0xfe75_0000, 0xfe76_0000, 0xfe77_0000];
pub const DATA: u64 = 0x00;
pub const DIRECTION: u64 = 0x08;
pub const LEVEL: u64 = 0x70;
pub const VERSION: u64 = 0x78;
/// What the manual says.
pub const MANUAL_VERSION: u32 = 0x0101_157c;
/// What all five banks report on RK3566 silicon.
pub const SILICON_VERSION: u32 = 0x0100_0c2b;

/// `GPIO<bank>_<group><n>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    bank: u8,
    index: u8,
}

impl Pin {
    pub const fn new(bank: u8, group: char, n: u8) -> Self {
        assert!(bank <= 4 && group as u32 >= 'A' as u32 && group as u32 <= 'D' as u32 && n <= 7);
        Self { bank, index: (group as u8 - b'A') * 8 + n }
    }
    pub const fn bank(self) -> u8 { self.bank }
    /// 0 to 31 within the bank.
    pub const fn index(self) -> u8 { self.index }
}

/// One bank that reported one of the two versions this driver writes to.
pub struct Bank<M: MmioSpace> {
    io: M,
    number: u8,
}

/// What bank `number` says about itself. Its clocks must run.
pub fn version(io: &impl MmioSpace, number: u8) -> SocResult<u32> {
    Ok(io.read32(BASES.get(usize::from(number)).ok_or(SocError::InvalidArg)? + VERSION))
}

impl<M: MmioSpace> Bank<M> {
    /// The bank's clocks must run. Only reads.
    pub fn open(io: M, number: u8) -> SocResult<Self> {
        if !matches!(version(&io, number)?, MANUAL_VERSION | SILICON_VERSION) { return Err(SocError::NoDevice); }
        Ok(Self { io, number })
    }

    fn check(&self, pin: Pin) -> SocResult<()> {
        if pin.bank == self.number { Ok(()) } else { Err(SocError::InvalidArg) }
    }

    /// Pins 0 to 15 are in the register at `off`, 16 to 31 in the next.
    fn set(&self, off: u64, pin: Pin, on: bool) {
        let bit = 1u32 << (pin.index % 16);
        self.io.write32(BASES[usize::from(self.number)] + off + 4 * u64::from(pin.index / 16), bit << 16 | if on { bit } else { 0 });
    }

    /// Drives `pin` at `high`. The value is in place before the pin becomes an output.
    pub fn set_output(&self, pin: Pin, high: bool) -> SocResult<()> {
        self.write(pin, high)?;
        self.set(DIRECTION, pin, true);
        Ok(())
    }

    pub fn set_input(&self, pin: Pin) -> SocResult<()> {
        self.check(pin)?;
        self.set(DIRECTION, pin, false);
        Ok(())
    }

    /// The level an output drives.
    pub fn write(&self, pin: Pin, high: bool) -> SocResult<()> {
        self.check(pin)?;
        self.set(DATA, pin, high);
        Ok(())
    }

    /// The level at the pin, whatever drives it.
    pub fn read(&self, pin: Pin) -> SocResult<bool> {
        self.check(pin)?;
        Ok(self.io.read32(BASES[usize::from(self.number)] + LEVEL) >> pin.index & 1 != 0)
    }
}

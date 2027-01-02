//! Chip identity and the ordered power transitions (`usb.rtl8822bu`, "Chip identity, power and
//! reset").
use crate::regs::{self as r, Bus, Step, Step::*};
use crate::Error;
use makepad_os_core::drv::Clock;
use makepad_os_core::safe_hw::UsbDeviceCap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChipIdentity {
    /// `SYS_CFG1` as read.
    pub word: u32,
    /// `SYS_CFG2` as read. Its low byte is only a chip ID candidate: reported, never checked.
    pub config2: u32,
}

impl ChipIdentity {
    /// 0 is cut A, 1 is B and so on.
    pub fn cut(self) -> u8 {
        (self.word >> 12) as u8 & 15
    }
    pub fn vendor(self) -> u8 {
        (self.word >> 16) as u8 & 15
    }
    pub fn test_silicon(self) -> bool {
        self.word & 1 << 23 != 0
    }
    pub fn two_by_two(self) -> bool {
        self.word & 1 << 27 != 0
    }
    pub fn super_speed(self) -> bool {
        self.config2 >> 24 == 0x20
    }
    /// An absent or powered-down block answers one of these words.
    pub fn plausible(self) -> bool {
        !matches!(self.word, 0 | 0xffff_ffff | 0xeaea_eaea)
    }
}

const CUT_C: u8 = 2;

const POWER_ON: &[Step] = &[
    // Leave the disabled state.
    Clear(0x004a, 1),
    Clear(0x0005, 0x98),
    // Core supply.
    Clear(0x0012, 1 << 1),
    Set(0x0012, 1),
    Set(0x0020, 1),
    DelayUs(1000),
    Clear(0x0000, 1 << 5),
    // Clock and power ready.
    Clear(0x0005, 0x1c),
    Poll(0x0006, 1 << 1, 1 << 1),
    // USB and wake gates.
    Write(0xff1a, 0),
    Set(0x0006, 1),
    Clear(0x0005, 1 << 7),
    Clear(0x0005, 0x18),
    Set(0x10c3, 1),
    // MAC enable: hardware clears the request.
    Set(0x0005, 1),
    Poll(0x0005, 1, 0),
    // Oscillator settings.
    Set(0x0020, 1 << 3),
];
const OSCILLATOR_CUT_C: &[Step] = &[Write(0x10a8, 0), Write(0x10a9, 0xef), Write(0x10aa, 0x0c)];
const OSCILLATOR: &[Step] = &[Write(0x0029, 0xf9), Clear(0x0024, 1 << 2), Set(0x00af, 1 << 5)];

const POWER_OFF: &[Step] = &[
    // Quiesce.
    Clear(0x0093, 1 << 3),
    Write(0x001f, 0),
    Write(0x00ef, 0),
    Write(0xff1a, 0x30),
    Clear(0x0049, 1 << 1),
    Set(0x0006, 1),
    Clear(0x0002, 1 << 1),
    Clear(0x10c3, 1),
    // MAC off.
    Set(0x0005, 1 << 1),
    Poll(0x0005, 1 << 1, 0),
    Clear(0x0020, 1 << 3),
    Set(0x0000, 1 << 5),
    // Disable.
    Write(0x0007, 0x20),
    Clear(0x0067, 1 << 5),
    Clear(0x004a, 1),
    Clear(0x0081, 0xc0),
    Set(0x0005, 1 << 3),
    Clear(0x0005, 1 << 4),
    Clear(0x0090, 1 << 1),
];

impl<D: UsbDeviceCap, C: Clock> Bus<D, C> {
    pub fn identity(&mut self) -> Result<ChipIdentity, Error> {
        Ok(ChipIdentity { word: self.read32(r::SYS_CFG1)?, config2: self.read32(r::SYS_CFG2)? })
    }

    /// The WLAN block takes the front-end pins, and baseband and RF go into reset.
    fn prepare(&mut self) -> Result<(), Error> {
        self.write8(r::RSV_CTRL, 0)?;
        self.set32(r::PAD_CTRL1, 3 << 28)?;
        self.clear32(r::LED_CFG, 3 << 25)?;
        self.set32(r::GPIO_MUXCFG, 1 << 2)?;
        self.clear8(r::SYS_FUNC_EN, 3)?;
        self.clear8(r::RF_CTRL, 7)?;
        self.clear32(r::WLRF1, 7 << 24)
    }

    fn mac_is_on(&mut self) -> Result<bool, Error> {
        if self.read16(r::MCUFW_CTRL)? == 0xc078 {
            let request = self.read8(r::USB_POWER_REQUEST)?;
            self.write8(r::USB_POWER_REQUEST, request ^ 0x80)?;
        }
        Ok(self.read8(r::CR)? != 0xea && self.read8(r::SYS_STATUS1)? & 1 == 0)
    }

    /// USB devices keep their state across a host restart: a running MAC is switched off first.
    pub fn power_on(&mut self, cut: u8) -> Result<(), Error> {
        self.prepare()?;
        if self.mac_is_on()? {
            self.power_off()?;
            self.prepare()?;
        }
        self.run("power-on", POWER_ON)?;
        if cut == CUT_C {
            self.run("power-on", OSCILLATOR_CUT_C)?;
        }
        self.run("power-on", OSCILLATOR)?;
        self.clear8(r::SYS_STATUS1, 1)?;
        self.enable_system()
    }

    fn enable_system(&mut self) -> Result<(), Error> {
        self.set32(r::CPU_DMEM_CON, 1 << 16 | 1 << 8)?;
        self.set8(r::SYS_CLK_CTRL, 0xdc)?;
        self.modify8(0x1103, 0x0f, 0x0c)?;
        if self.read32(r::MCUFW_CTRL)? & 1 << 20 != 0 {
            self.clear32(r::MCUFW_CTRL, 1 << 20)?;
            self.clear32(r::GPIO_MUXCFG, 1 << 19)?;
        }
        Ok(())
    }

    pub fn power_off(&mut self) -> Result<(), Error> {
        self.run("power-off", POWER_OFF)
    }
}

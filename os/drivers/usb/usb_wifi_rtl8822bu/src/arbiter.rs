//! The antenna arbiter between WLAN, Bluetooth and LTE (`usb.rtl8822bu`, "Transmit scheduling
//! and the antenna arbiter"). Without its grant every transmit queue waits, also on a board
//! without Bluetooth. This driver runs WLAN alone, so the grant is fixed and never negotiated.
use crate::regs::{self as r, Bus};
use crate::{Efuse, Error};
use makepad_os_core::{drv::Clock, safe_hw::UsbDeviceCap};

const CONTROL: u16 = 0x1700;
const WRITE_DATA: u16 = 0x1704;
const READ_DATA: u16 = 0x1708;
const READY: u32 = 1 << 29;
const READ: u32 = 0x800f_0000;
const WRITE: u32 = 0xc00f_0000;

/// The indirect word with the grants and the LTE coexistence switch.
const GRANTS: u16 = 0x38;
const LTE_COEXISTENCE: u32 = 1 << 7;
const WLAN_OVER_LTE: u16 = 0xa0;
const BLUETOOTH_OVER_LTE: u16 = 0xa4;

/// Both copies of each grant field: 1 forces a grant low, 3 forces it high.
const BLUETOOTH_GRANT: u32 = 3 << 14 | 3 << 10;
const BLUETOOTH_LOW: u32 = 1 << 14 | 1 << 10;
const WLAN_GRANT: u32 = 3 << 12 | 3 << 8;
const WLAN_ONLY: u32 = BLUETOOTH_LOW | WLAN_GRANT;

/// `0x0070[26]` by its byte: the antenna path belongs to WLAN.
const PATH_OWNER: u16 = 0x0073;
const PATH_OWNER_WLAN: u8 = 1 << 2;

impl<D: UsbDeviceCap, C: Clock> Bus<D, C> {
    fn arbiter_ready(&mut self) -> Result<(), Error> {
        self.poll("antenna arbiter", 10, 100_000, |bus| Ok(bus.read32(CONTROL)? & READY != 0))
    }

    fn arbiter_read(&mut self, word: u16) -> Result<u32, Error> {
        self.arbiter_ready()?;
        self.write32(CONTROL, READ | u32::from(word))?;
        self.read32(READ_DATA)
    }

    fn arbiter_write(&mut self, word: u16, value: u32) -> Result<(), Error> {
        self.arbiter_ready()?;
        self.write32(WRITE_DATA, value)?;
        self.write32(CONTROL, WRITE | u32::from(word))
    }

    fn arbiter_modify(&mut self, word: u16, mask: u32, value: u32) -> Result<(), Error> {
        let old = self.arbiter_read(word)?;
        self.arbiter_write(word, old & !mask | value & mask)
    }

    /// The firmware download may reset the arbiter: its caller keeps this word across it.
    pub fn save_grants(&mut self) -> Result<u32, Error> {
        self.arbiter_read(GRANTS)
    }
    pub fn restore_grants(&mut self, word: u32) -> Result<(), Error> {
        self.arbiter_write(GRANTS, word)
    }

    /// Gives WLAN the antenna for good. Needed again after each firmware download.
    pub fn grant_antenna(&mut self, efuse: &Efuse) -> Result<(), Error> {
        self.set8(r::SYS_FUNC_EN, 3)?;
        self.write8(0x0974, 0xff)?;
        self.clear8(0x1991, 3)?;
        self.clear8(0x0cbe, 1 << 3)?;
        self.arbiter_modify(GRANTS, LTE_COEXISTENCE, 0)?;
        self.arbiter_modify(WLAN_OVER_LTE, 0xffff, 0xffff)?;
        self.arbiter_modify(BLUETOOTH_OVER_LTE, 0xffff, 0xffff)?;
        self.set8(PATH_OWNER, PATH_OWNER_WLAN)?;

        // Debug, LED and flash functions release their pins.
        self.write8(0xff1a, 0)?;
        self.clear32(r::PAD_CTRL1, 1 << 24 | 1 << 20 | 1 << 15)?;
        self.clear32(r::GPIO_MUXCFG, 1 << 19)?;
        self.clear8(PATH_OWNER, 1 << 3)?;

        self.set8(r::BCN_CTRL, 1 << 3)?;
        self.modify8(0x0790, 0x3f, 5)?;
        self.write8(0x0778, 1)?;
        self.set32(r::GPIO_MUXCFG, 1 << 9 | 1 << 5)?;
        self.modify8(0x04c6, 3 << 4, 1 << 4)?;
        self.modify16(0x0762, 1 << 12, 1 << 12)?;
        // Responses, beacons and the beacon queue go first.
        self.set32(0x06cc, 1 << 27 | 1 << 4 | 1 << 3)?;

        self.arbiter_modify(GRANTS, BLUETOOTH_GRANT, BLUETOOTH_LOW)?;
        self.arbiter_modify(GRANTS, WLAN_GRANT, WLAN_GRANT)?;
        self.set8(PATH_OWNER, PATH_OWNER_WLAN)?;

        let rfe_type = efuse.rfe_type();
        // These board types have no antenna switch.
        if !matches!(rfe_type, Some(0x12 | 0x15 | 0x16)) {
            self.modify32(r::LED_CFG, 3 << 23, 1 << 24)?;
            self.write8(0x0cb4, 0x77)?;
            // The 2.4 GHz position: a tune sets its own band's.
            self.modify8(0x0cbd, 3, 2)?;
        }
        // Tells Bluetooth that WLAN is on.
        self.write16(0x00aa, if matches!(rfe_type, Some(2 | 4)) { 0x8103 } else { 0x8003 })?;
        if efuse.shared_antenna() {
            self.write32(0x06c0, 0x5555_5555)?;
            self.write32(0x06c4, 0x5555_5555)?;
            self.write32(0x06c8, 0xf0ff_ffff)?;
        }
        if self.arbiter_read(GRANTS)? & (BLUETOOTH_GRANT | WLAN_GRANT) != WLAN_ONLY {
            return Err(Error::Radio("antenna grant"));
        }
        Ok(())
    }
}

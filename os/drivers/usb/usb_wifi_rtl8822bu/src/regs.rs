//! Register access over endpoint zero (`usb.rtl8822bu`, "Register access over endpoint zero").
use crate::Error;
use makepad_os_core::drv::Clock;
use makepad_os_core::{safe_hw::{UsbDeviceCap, UsbError}, usb::SetupPacket};

pub const SYS_FUNC_EN: u16 = 0x0002;
pub const SYS_CLK_CTRL: u16 = 0x0003;
pub const RSV_CTRL: u16 = 0x001c;
pub const CPU_HOLD: u16 = 0x001d;
pub const RF_CTRL: u16 = 0x001f;
pub const AFE_CTRL: u16 = 0x0024;
pub const AFE_CTRL_HI: u16 = 0x0028;
pub const EFUSE_CTRL: u16 = 0x0030;
pub const LDO_EFUSE_CTRL: u16 = 0x0034;
pub const GPIO_MUXCFG: u16 = 0x0040;
pub const LED_CFG: u16 = 0x004c;
pub const PAD_CTRL1: u16 = 0x0064;
pub const MCUFW_CTRL: u16 = 0x0080;
pub const WLRF1: u16 = 0x00ec;
pub const SYS_CFG1: u16 = 0x00f0;
pub const SYS_STATUS1: u16 = 0x00f5;
pub const SYS_CFG2: u16 = 0x00fc;
pub const CR: u16 = 0x0100;
pub const CR_NETWORK_TYPE: u16 = 0x0102;
pub const TXDMA_PQ_MAP: u16 = 0x010c;
pub const RXFF_BNDY: u16 = 0x011c;
pub const HMETFR: u16 = 0x01cc;
pub const HMEBOX: u16 = 0x01d0;
pub const HMEBOX_EXT: u16 = 0x01f0;
pub const FIFOPAGE_CTRL: u16 = 0x0204;
pub const AUTO_LLT: u16 = 0x0208;
pub const TXDMA_OFFSET_CHK: u16 = 0x020c;
pub const TXDMA_STATUS: u16 = 0x0210;
pub const RQPN_CTRL_2: u16 = 0x022c;
pub const PAGES_HIGH: u16 = 0x0230;
pub const PAGES_LOW: u16 = 0x0234;
pub const PAGES_NORMAL: u16 = 0x0238;
pub const PAGES_EXTRA: u16 = 0x023c;
pub const PAGES_PUBLIC: u16 = 0x0240;
pub const RXDMA_AGG_PG_TH: u16 = 0x0280;
pub const RXDMA_MODE: u16 = 0x0290;
pub const FWHW_TXQ_CTRL: u16 = 0x0420;
pub const CCK_CHECK: u16 = 0x0454;
pub const DATA_SC: u16 = 0x0483;
pub const COMPANION: u16 = 0x04e0;
pub const TX_PAUSE: u16 = 0x0522;
pub const BCN_CTRL: u16 = 0x0550;
pub const RCR: u16 = 0x0608;
pub const MACID: u16 = 0x0610;
pub const BSSID: u16 = 0x0618;
pub const MAR: u16 = 0x0620;
pub const WMAC_MODE: u16 = 0x0668;
pub const RXFLTMAP_MGMT: u16 = 0x06a0;
pub const RXFLTMAP_CTRL: u16 = 0x06a2;
pub const RXFLTMAP_DATA: u16 = 0x06a4;
pub const BSS_AID: u16 = 0x06a8;
pub const TCR: u16 = 0x0604;
pub const WMAC_OPTION: u16 = 0x07d0;
pub const PHY_ENABLE: u16 = 0x0808;
pub const TX_PATH: u16 = 0x080c;
pub const CPU_DMEM_CON: u16 = 0x1080;
pub const FW_DIAGNOSTIC: u16 = 0x10fc;
pub const H2C_READ_PTR: u16 = 0x10d0;
pub const H2C_WRITE_PTR: u16 = 0x10d4;
pub const DDMA_SOURCE: u16 = 0x1200;
pub const DDMA_DEST: u16 = 0x1204;
pub const DDMA_CONTROL: u16 = 0x1208;
pub const H2CQ_CSR: u16 = 0x1330;
pub const IQK_STATUS: u16 = 0x1bf0;
pub const USB_POWER_REQUEST: u16 = 0xfe58;

const VENDOR_REQUEST: u8 = 0x05;
const READ_MS: u32 = 1000;
const WRITE_MS: u32 = 500;

pub struct Bus<D, C> {
    pub dev: D,
    pub clock: C,
}

/// One byte of a power sequence.
#[derive(Clone, Copy)]
pub enum Step {
    Clear(u16, u8),
    Set(u16, u8),
    Write(u16, u8),
    /// Until the masked bits read as the value.
    Poll(u16, u8, u8),
    DelayUs(u32),
}

impl<D: UsbDeviceCap, C: Clock> Bus<D, C> {
    fn now_us(&self) -> u64 {
        self.clock.now_ns() / 1000
    }

    /// At least `us`: the clock's wait may end early.
    pub fn delay_us(&self, us: u32) {
        let end = self.clock.now_ns().saturating_add(u64::from(us) * 1000);
        loop {
            match end.saturating_sub(self.clock.now_ns()) {
                0 => return,
                left => self.clock.wait(left),
            }
        }
    }

    /// Never retried here: the caller knows whether repeating an access is safe.
    fn transfer(&mut self, request_type: u8, reg: u16, data: &mut [u8], timeout_ms: u32) -> Result<(), Error> {
        let setup = SetupPacket::new(request_type, VENDOR_REQUEST, reg, 0, data.len() as u16);
        if self.dev.control_transfer(setup, data, timeout_ms)? != data.len() {
            return Err(UsbError::Io.into());
        }
        Ok(())
    }

    fn access(&mut self, request_type: u8, reg: u16, data: &mut [u8], timeout_ms: u32) -> Result<(), Error> {
        if usize::from(reg) % data.len() != 0 {
            return Err(UsbError::InvalidArg.into());
        }
        self.transfer(request_type, reg, data, timeout_ms)?;
        if matches!(reg, 0x0000..=0x00ff | 0x1000..=0x10ff) {
            // The always-on blocks need the lowest byte moved repeated to this address.
            self.transfer(0x40, COMPANION, &mut [data[0]], WRITE_MS)?;
        }
        Ok(())
    }

    pub fn read8(&mut self, reg: u16) -> Result<u8, Error> {
        let mut b = [0; 1];
        self.access(0xc0, reg, &mut b, READ_MS)?;
        Ok(b[0])
    }
    pub fn read16(&mut self, reg: u16) -> Result<u16, Error> {
        let mut b = [0; 2];
        self.access(0xc0, reg, &mut b, READ_MS)?;
        Ok(u16::from_le_bytes(b))
    }
    pub fn read32(&mut self, reg: u16) -> Result<u32, Error> {
        let mut b = [0; 4];
        self.access(0xc0, reg, &mut b, READ_MS)?;
        Ok(u32::from_le_bytes(b))
    }
    pub fn write8(&mut self, reg: u16, v: u8) -> Result<(), Error> {
        self.access(0x40, reg, &mut [v], WRITE_MS)
    }
    pub fn write16(&mut self, reg: u16, v: u16) -> Result<(), Error> {
        self.access(0x40, reg, &mut v.to_le_bytes(), WRITE_MS)
    }
    pub fn write32(&mut self, reg: u16, v: u32) -> Result<(), Error> {
        self.access(0x40, reg, &mut v.to_le_bytes(), WRITE_MS)
    }

    /// Replaces the bits of `mask` with those of `value` (already in position).
    pub fn modify8(&mut self, reg: u16, mask: u8, value: u8) -> Result<(), Error> {
        let old = self.read8(reg)?;
        self.write8(reg, old & !mask | value & mask)
    }
    pub fn modify16(&mut self, reg: u16, mask: u16, value: u16) -> Result<(), Error> {
        let old = self.read16(reg)?;
        self.write16(reg, old & !mask | value & mask)
    }
    pub fn modify32(&mut self, reg: u16, mask: u32, value: u32) -> Result<(), Error> {
        let old = self.read32(reg)?;
        self.write32(reg, old & !mask | value & mask)
    }
    pub fn set8(&mut self, reg: u16, bits: u8) -> Result<(), Error> {
        self.modify8(reg, bits, bits)
    }
    pub fn clear8(&mut self, reg: u16, bits: u8) -> Result<(), Error> {
        self.modify8(reg, bits, 0)
    }
    pub fn set32(&mut self, reg: u16, bits: u32) -> Result<(), Error> {
        self.modify32(reg, bits, bits)
    }
    pub fn clear32(&mut self, reg: u16, bits: u32) -> Result<(), Error> {
        self.modify32(reg, bits, 0)
    }

    /// Repeats `ready` every `every_us` for at most `budget_us`; `what` names the timeout.
    pub fn poll(
        &mut self,
        what: &'static str,
        every_us: u32,
        budget_us: u64,
        mut ready: impl FnMut(&mut Self) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let deadline = self.now_us().saturating_add(budget_us);
        loop {
            if ready(self)? {
                return Ok(());
            }
            if self.now_us() >= deadline {
                return Err(Error::Timeout(what));
            }
            self.delay_us(every_us);
        }
    }

    /// The whole transfer on a bulk OUT endpoint.
    pub fn bulk_out_all(&mut self, endpoint: u8, data: &[u8]) -> Result<(), Error> {
        if self.dev.bulk_out(endpoint, data, WRITE_MS)? != data.len() {
            return Err(UsbError::Io.into());
        }
        Ok(())
    }

    pub fn run(&mut self, what: &'static str, steps: &[Step]) -> Result<(), Error> {
        for &step in steps {
            match step {
                Step::Clear(reg, bits) => self.clear8(reg, bits)?,
                Step::Set(reg, bits) => self.set8(reg, bits)?,
                Step::Write(reg, value) => self.write8(reg, value)?,
                Step::Poll(reg, mask, value) => {
                    self.poll(what, 50, 1_000_000, |bus| Ok(bus.read8(reg)? & mask == value))?
                }
                Step::DelayUs(us) => self.delay_us(us),
            }
        }
        Ok(())
    }
}

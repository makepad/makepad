//! Rockchip RK3x I2C master (polled) at any base and input clock, and the DHO900's power chips
//! on it: the RK808 PMIC and the SYR827/SYR828 CPU-cluster buck regulators.
//!
//! A transfer runs in phases the controller reports in `IPD`: START, then up to 32 bytes
//! moved per `MTXCNT`/`MRXCNT` write (MBTF/MBRF), then STOP. A NAK sets NAKRCV.

use crate::mmio::{poll_until, MmioSpace};
use crate::{SocError, SocResult};

pub const I2C0_BASE: u64 = 0xFF3C_0000;
pub const I2C2_BASE: u64 = 0xFF12_0000;

pub const CON: u64 = 0x00;
pub const CLKDIV: u64 = 0x04;
pub const MRXADDR: u64 = 0x08;
pub const MRXRADDR: u64 = 0x0C;
pub const MTXCNT: u64 = 0x10;
pub const MRXCNT: u64 = 0x14;
pub const IEN: u64 = 0x18;
pub const IPD: u64 = 0x1C;
pub const FCNT: u64 = 0x20;
pub const TXDATA0: u64 = 0x100;
pub const RXDATA0: u64 = 0x200;

pub const CON_EN: u32 = 1 << 0;
pub const CON_MOD_TX: u32 = 0 << 1;
/// Transmit the address (and register) in `MRXADDR`/`MRXRADDR`, then receive.
pub const CON_MOD_TRX: u32 = 1 << 1;
pub const CON_MOD_RX: u32 = 2 << 1;
pub const CON_START: u32 = 1 << 3;
pub const CON_STOP: u32 = 1 << 4;
/// NAK the last received byte (the end of a read).
pub const CON_LASTACK: u32 = 1 << 5;
/// Stop the transfer when a NAK is received.
pub const CON_ACTACK: u32 = 1 << 6;
/// RK3399 v1 timing bits (`SDA_CFG`/`STA_CFG`/`STO_CFG`) inherited from firmware or init.
pub const CON_TIMING_MASK: u32 = 0xFF00;

pub const IPD_MBTF: u32 = 1 << 2;
pub const IPD_MBRF: u32 = 1 << 3;
pub const IPD_START: u32 = 1 << 4;
pub const IPD_STOP: u32 = 1 << 5;
pub const IPD_NAKRCV: u32 = 1 << 6;
pub const IPD_ALL: u32 = 0x7F;
/// Address-valid bit of `MRXADDR` / `MRXRADDR` (low byte only).
pub const ADDR_VALID_LOW: u32 = 1 << 24;
/// The same for the second byte, which goes out after the low one.
pub const ADDR_VALID_MID: u32 = 1 << 25;

/// `CON[31:16]`: the controller version, 3 in the RK3568's manual.
pub const CON_VERSION_SHIFT: u32 = 16;

/// Bytes the data registers hold per phase.
pub const FIFO_BYTES: usize = 32;
/// How long one phase may take, a target that stretches the clock included.
pub const TIMEOUT_US: u64 = 20_000;

/// Register-level access to I2C targets, so chip helpers work over any bus (and a mock).
pub trait I2cBus {
    /// Writes `data` to register `reg` of 7-bit target `addr`.
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> SocResult<()>;
    /// Reads `buf.len()` bytes from register `reg` on.
    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> SocResult<()>;

    fn read_u8(&mut self, addr: u8, reg: u8) -> SocResult<u8> {
        let mut b = [0u8];
        self.read_reg(addr, reg, &mut b)?;
        Ok(b[0])
    }
    fn write_u8(&mut self, addr: u8, reg: u8, v: u8) -> SocResult<()> {
        self.write_reg(addr, reg, &[v])
    }
    fn update_u8(&mut self, addr: u8, reg: u8, mask: u8, v: u8) -> SocResult<()> {
        let old = self.read_u8(addr, reg)?;
        self.write_u8(addr, reg, (old & !mask) | (v & mask))
    }
}

/// `(divl, divh)` for `CLKDIV`: SCL low lasts `8 * (divl + 1)` input clocks and high
/// `8 * (divh + 1)`, so the rate is `clk / (8 * (divl + divh + 2))`, rounded down to at most
/// `scl_hz` while enforcing I2C spec minimum `t_LOW` (including 30 ns fall time) and `t_HIGH`.
pub fn clk_divisors(clk_hz: u64, scl_hz: u64) -> SocResult<(u16, u16)> {
    if scl_hz == 0 || clk_hz < 16 * scl_hz {
        return Err(SocError::InvalidArg);
    }
    let (min_low_ns, min_high_ns): (u64, u64) = if scl_hz <= 100_000 {
        (4_730, 4_000)
    } else if scl_hz <= 400_000 {
        (1_330, 600)
    } else {
        (530, 260)
    };
    let min_l_ticks = (u128::from(clk_hz) * u128::from(min_low_ns)).div_ceil(8_000_000_000).max(1);
    let min_h_ticks = (u128::from(clk_hz) * u128::from(min_high_ns)).div_ceil(8_000_000_000).max(1);
    if min_l_ticks > 0x1_0000 || min_h_ticks > 0x1_0000 {
        return Err(SocError::InvalidArg);
    }
    let n = clk_hz.div_ceil(8 * scl_hz); // divl + divh + 2
    let sum = n - 2;
    let divh = (sum / 2).max((min_h_ticks - 1) as u64);
    let divl = (sum - sum / 2).max((min_l_ticks - 1) as u64);
    if divl > 0xFFFF || divh > 0xFFFF {
        return Err(SocError::InvalidArg);
    }
    Ok((divl as u16, divh as u16))
}

pub fn scl_rate(clk_hz: u64, divl: u16, divh: u16) -> u64 {
    clk_hz / (8 * (u64::from(divl) + u64::from(divh) + 2))
}

pub struct I2c<M: MmioSpace> {
    mmio: M,
    base: u64,
    timeout_us: u64,
}

impl<M: MmioSpace> I2c<M> {
    pub fn new(mmio: M, base: u64) -> Self {
        Self { mmio, base, timeout_us: TIMEOUT_US }
    }

    /// Another bound for each phase, for a target that stretches the clock longer or less.
    pub fn with_timeout_us(self, timeout_us: u64) -> Self {
        Self { timeout_us, ..self }
    }

    pub fn version(&self) -> u32 {
        self.r(CON) >> CON_VERSION_SHIFT
    }

    fn r(&self, off: u64) -> u32 {
        self.mmio.read32(self.base + off)
    }
    fn w(&self, off: u64, v: u32) {
        self.mmio.write32(self.base + off, v)
    }
    fn con_timing(&self) -> u32 {
        self.r(CON) & CON_TIMING_MASK
    }

    /// Programs the bus rate from the controller's input clock; returns the SCL rate reached.
    pub fn init(&mut self, clk_hz: u64, scl_hz: u64) -> SocResult<u64> {
        let (divl, divh) = clk_divisors(clk_hz, scl_hz)?;
        Ok(self.init_divisors(clk_hz, divl, divh))
    }

    /// As `init`, with the `CLKDIV` fields a board chose for its bus.
    pub fn init_divisors(&mut self, clk_hz: u64, divl: u16, divh: u16) -> u64 {
        let timing = self.con_timing();
        self.w(CON, timing);
        self.w(IEN, 0);
        self.w(IPD, IPD_ALL);
        self.w(CLKDIV, (u32::from(divh) << 16) | u32::from(divl));
        scl_rate(clk_hz, divl, divh)
    }

    fn wait(&self, bits: u32) -> SocResult<u32> {
        let mut seen = 0;
        poll_until(&self.mmio, self.timeout_us, || {
            seen = self.r(IPD);
            seen & (bits | IPD_NAKRCV) != 0
        })?;
        self.w(IPD, seen & (bits | IPD_NAKRCV));
        if seen & IPD_NAKRCV != 0 {
            return Err(SocError::Nak);
        }
        Ok(seen)
    }

    fn start(&self, mode: u32) -> SocResult<()> {
        let timing = self.con_timing();
        self.w(IPD, IPD_ALL);
        self.w(CON, timing | CON_EN | mode | CON_START | CON_ACTACK);
        self.wait(IPD_START).map(|_| ())
    }

    /// Ends the transfer whose bytes went as `sent` says. A STOP that never completes leaves the bus
    /// in an unknown state, so it is reported before a NAK, which a caller may tolerate.
    /// Returns the `IPD` that showed the STOP.
    fn stop(&self, sent: SocResult<()>) -> SocResult<u32> {
        let timing = self.con_timing();
        self.w(CON, timing | CON_EN | CON_STOP);
        let mut seen = 0;
        let stopped = poll_until(&self.mmio, self.timeout_us, || {
            seen = self.r(IPD);
            seen & IPD_STOP != 0
        });
        self.w(CON, timing);
        // Also after a timeout: the next start resets the state machine.
        self.w(IPD, IPD_ALL);
        stopped.and(sent).map(|()| seen)
    }

    /// As `stop`, for a write: a NAK that shows only with the STOP still means a refused byte.
    /// A read ends with a NAK of its own, so there it says nothing.
    fn stop_write(&self, sent: SocResult<()>) -> SocResult<()> {
        if self.stop(sent)? & IPD_NAKRCV != 0 { Err(SocError::Nak) } else { Ok(()) }
    }

    fn load_tx(&self, bytes: &[u8]) {
        for (i, chunk) in bytes.chunks(4).enumerate() {
            let mut word = [0u8; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            self.w(TXDATA0 + i as u64 * 4, u32::from_le_bytes(word));
        }
        self.w(MTXCNT, bytes.len() as u32);
    }

    /// START, then `head` (the address byte and what follows it) and `data`.
    fn transmit(&self, head: &[u8], data: &[u8]) -> SocResult<()> {
        self.start(CON_MOD_TX)?;
        let timing = self.con_timing();
        let mut first = [0u8; FIFO_BYTES];
        let h = head.len();
        first[..h].copy_from_slice(head);
        let n = data.len().min(FIFO_BYTES - h);
        first[h..h + n].copy_from_slice(&data[..n]);
        self.w(CON, timing | CON_EN | CON_MOD_TX | CON_ACTACK);
        self.load_tx(&first[..h + n]);
        self.wait(IPD_MBTF)?;
        for chunk in data[n..].chunks(FIFO_BYTES) {
            self.load_tx(chunk);
            self.wait(IPD_MBTF)?;
        }
        Ok(())
    }

    /// `reg` is the register address as `MRXRADDR` takes it, with its valid flags.
    fn receive(&self, addr: u8, reg: u32, buf: &mut [u8]) -> SocResult<()> {
        // The mode writes the target address (bit 0 = 0) and the register, then issues the
        // repeated START and the read address by itself (rk3566.rk3566-soc-io-map, I2C).
        self.w(MRXADDR, (u32::from(addr) << 1) | ADDR_VALID_LOW);
        self.w(MRXRADDR, reg);
        self.start(CON_MOD_TRX)?;
        self.receive_blocks(CON_MOD_TRX, buf)
    }

    /// The bytes of a read, a block per `MRXCNT` write: the first in `first_mode`, any further
    /// in the mode that only receives. Only the last byte of all is not acknowledged.
    fn receive_blocks(&self, first_mode: u32, buf: &mut [u8]) -> SocResult<()> {
        let timing = self.con_timing();
        let total = buf.len();
        let mut done = 0;
        for chunk in buf.chunks_mut(FIFO_BYTES) {
            let mode = if done == 0 { first_mode } else { CON_MOD_RX };
            let last = if done + chunk.len() == total { CON_LASTACK } else { 0 };
            self.w(CON, timing | CON_EN | mode | last | CON_ACTACK);
            self.w(MRXCNT, chunk.len() as u32);
            self.wait(IPD_MBRF)?;
            for (i, b) in chunk.iter_mut().enumerate() {
                *b = (self.r(RXDATA0 + (i / 4) as u64 * 4) >> ((i % 4) * 8)) as u8;
            }
            done += chunk.len();
        }
        Ok(())
    }

    fn read_at(&mut self, addr: u8, reg: u32, buf: &mut [u8]) -> SocResult<()> {
        if addr > 0x7F || buf.is_empty() {
            return Err(SocError::InvalidArg);
        }
        let r = self.receive(addr, reg, buf);
        self.stop(r).map(|_| ())
    }

    /// As `read_reg`, for a target whose register addresses have 16 bits, high byte first. The
    /// controller sends the lowest byte of `MRXRADDR` first.
    pub fn read_reg16(&mut self, addr: u8, reg: u16, buf: &mut [u8]) -> SocResult<()> {
        self.read_at(addr, u32::from(reg.swap_bytes()) | ADDR_VALID_LOW | ADDR_VALID_MID, buf)
    }

    /// Writes `data` as one plain transaction, for a target without registers.
    pub fn write_plain(&mut self, addr: u8, data: &[u8]) -> SocResult<()> {
        if addr > 0x7F {
            return Err(SocError::InvalidArg);
        }
        let r = self.transmit(&[addr << 1], data);
        self.stop_write(r)
    }

    /// Reads `buf.len()` bytes as one plain transaction: no register, no repeated START. The
    /// receive mode sends nothing, so the address goes out first, in the transmit mode.
    pub fn read_plain(&mut self, addr: u8, buf: &mut [u8]) -> SocResult<()> {
        if addr > 0x7F || buf.is_empty() {
            return Err(SocError::InvalidArg);
        }
        let r = self.transmit(&[(addr << 1) | 1], &[]).and_then(|()| self.receive_blocks(CON_MOD_RX, buf));
        self.stop(r).map(|_| ())
    }
}

impl<M: MmioSpace> I2cBus for I2c<M> {
    fn write_reg(&mut self, addr: u8, reg: u8, data: &[u8]) -> SocResult<()> {
        if addr > 0x7F {
            return Err(SocError::InvalidArg);
        }
        let r = self.transmit(&[addr << 1, reg], data);
        self.stop_write(r)
    }

    fn read_reg(&mut self, addr: u8, reg: u8, buf: &mut [u8]) -> SocResult<()> {
        self.read_at(addr, u32::from(reg) | ADDR_VALID_LOW, buf)
    }
}

/// Rockchip RK808 PMIC at 0x1B on I2C0.
pub mod rk808 {
    use super::I2cBus;
    use crate::{SocError, SocResult};

    pub const ADDR: u8 = 0x1B;
    pub const ID_MSB: u8 = 0x17;
    pub const ID_LSB: u8 = 0x18;
    pub const ID_MASK: u16 = 0xFFF0;
    pub const RK808_ID: u16 = 0x0000;
    pub const VB_MON_REG: u8 = 0x21;
    pub const DCDC_EN_REG: u8 = 0x23;
    pub const LDO_EN_REG: u8 = 0x24;
    pub const DCDC_UV_ACT_REG: u8 = 0x28;
    pub const BUCK1_CONFIG_REG: u8 = 0x2E;
    pub const BUCK1_ON_VSEL: u8 = 0x2F;
    pub const BUCK2_CONFIG_REG: u8 = 0x32;
    pub const BUCK2_ON_VSEL: u8 = 0x33;
    pub const BUCK3_CONFIG_REG: u8 = 0x36;
    pub const BUCK4_CONFIG_REG: u8 = 0x37;
    pub const LDO1_ON_VSEL: u8 = 0x3B;
    pub const DEVCTRL_REG: u8 = 0x4B;
    pub const INT_STS_REG1: u8 = 0x4C;
    pub const INT_STS_MSK_REG1: u8 = 0x4D;
    pub const INT_STS_REG2: u8 = 0x4E;
    pub const INT_STS_MSK_REG2: u8 = 0x4F;
    pub const IO_POL_REG: u8 = 0x50;
    /// BUCK1/BUCK2: 712.5 mV + 12.5 mV per step, 6 bits (up to 1.5 V).
    pub const BUCK_MIN_UV: u32 = 712_500;
    pub const BUCK_STEP_UV: u32 = 12_500;
    pub const BUCK_SEL_MAX: u8 = 63;

    pub fn chip_id(bus: &mut impl I2cBus) -> SocResult<(u8, u8)> {
        Ok((bus.read_u8(ADDR, ID_MSB)?, bus.read_u8(ADDR, ID_LSB)?))
    }

    /// Verifies that a live RK808 PMIC is answering at `0x1B` before any regulator write.
    ///
    /// Checks all five invariants:
    /// 1. `(id_msb << 8 | id_lsb) & 0xFFF0 == 0x0000` (RK808 chip ID; low nibble is silicon revision),
    /// 2. `dcdc_en & 0x0F == 0x0F && dcdc_en != 0xFF` (all 4 core bucks on, not floating high),
    /// 3. `ldo_en != 0x00` (not stuck low; `0xFF` is valid),
    /// 4. `buck1_uv` in `750_000..=1_350_000`,
    /// 5. `buck2_uv` in `750_000..=1_350_000`.
    pub fn verify_live(bus: &mut impl I2cBus) -> SocResult<((u8, u8), u32, u32)> {
        let (id_msb, id_lsb) = chip_id(bus)?;
        let id = (u16::from(id_msb) << 8) | u16::from(id_lsb);
        if (id & ID_MASK) != RK808_ID {
            return Err(SocError::NoDevice);
        }
        let dcdc_en = bus.read_u8(ADDR, DCDC_EN_REG)?;
        if (dcdc_en & 0x0F) != 0x0F || dcdc_en == 0xFF {
            return Err(SocError::NoDevice);
        }
        let ldo_en = bus.read_u8(ADDR, LDO_EN_REG)?;
        if ldo_en == 0x00 {
            return Err(SocError::NoDevice);
        }
        let buck1_uv = buck_voltage_uv(bus, 1)?;
        if !(750_000..=1_350_000).contains(&buck1_uv) {
            return Err(SocError::NoDevice);
        }
        let buck2_uv = buck_voltage_uv(bus, 2)?;
        if !(750_000..=1_350_000).contains(&buck2_uv) {
            return Err(SocError::NoDevice);
        }
        Ok(((id_msb, id_lsb), buck1_uv, buck2_uv))
    }

    pub fn buck_enabled(bus: &mut impl I2cBus, buck: u8) -> SocResult<bool> {
        if !(1..=4).contains(&buck) {
            return Err(SocError::InvalidArg);
        }
        Ok(bus.read_u8(ADDR, DCDC_EN_REG)? & (1 << (buck - 1)) != 0)
    }

    pub fn ldo_enabled(bus: &mut impl I2cBus, ldo: u8) -> SocResult<bool> {
        if !(1..=8).contains(&ldo) {
            return Err(SocError::InvalidArg);
        }
        Ok(bus.read_u8(ADDR, LDO_EN_REG)? & (1 << (ldo - 1)) != 0)
    }

    fn buck_reg(buck: u8) -> SocResult<u8> {
        match buck {
            1 => Ok(BUCK1_ON_VSEL),
            2 => Ok(BUCK2_ON_VSEL),
            _ => Err(SocError::InvalidArg),
        }
    }

    pub fn buck_voltage_uv(bus: &mut impl I2cBus, buck: u8) -> SocResult<u32> {
        let sel = bus.read_u8(ADDR, buck_reg(buck)?)? & 0x3F;
        Ok(BUCK_MIN_UV + u32::from(sel) * BUCK_STEP_UV)
    }

    /// Sets BUCK1 or BUCK2 to the lowest step at or above `uv`, within `[min_uv, max_uv]` (the
    /// rail's safe window, which the caller knows from the board).
    pub fn set_buck_voltage_uv(bus: &mut impl I2cBus, buck: u8, uv: u32, min_uv: u32, max_uv: u32) -> SocResult<u32> {
        if uv < min_uv || uv > max_uv || uv < BUCK_MIN_UV {
            return Err(SocError::InvalidArg);
        }
        let sel = (uv - BUCK_MIN_UV).div_ceil(BUCK_STEP_UV);
        let got = BUCK_MIN_UV + sel * BUCK_STEP_UV;
        if sel > u32::from(BUCK_SEL_MAX) || got > max_uv {
            return Err(SocError::InvalidArg);
        }
        bus.update_u8(ADDR, buck_reg(buck)?, 0x3F, sel as u8)?;
        Ok(got)
    }

    /// Applies verified DHO924S cold power-on RK808 non-VSEL configuration (W1C IRQ clear/mask,
    /// DCDC UV action `0x10`, buck ramp/PWM configs `0x2E/32/36/37`, writable `VB_MON[4,2:0]=0x17`
    /// while preserving RO/reserved bits `[7,6,5,3]` including `PLUG_IN_STS` bit 6, and active-high
    /// DVS `IO_POL=0x06` for tied-low DHO924S DVS pins so `ON_VSEL` stays active) without modifying
    /// any `VSEL` or enable byte. Returns the number of register writes performed.
    pub fn init_dho924s_cold(bus: &mut impl I2cBus) -> SocResult<u32> {
        let mut writes = 0u32;
        for reg in [INT_STS_REG1, INT_STS_REG2] {
            let sts = bus.read_u8(ADDR, reg)?;
            if sts != 0 {
                bus.write_u8(ADDR, reg, sts)?;
                writes += 1;
            }
        }
        // RK808 VB_MON_REG bits [7,6,5,3] are RO/reserved (bit 6 = PLUG_IN_STS); only [4,2:0] = 0x17 are writable.
        let vb_mon = bus.read_u8(ADDR, VB_MON_REG)?;
        if (vb_mon & 0x17) != 0x17 {
            bus.write_u8(ADDR, VB_MON_REG, (vb_mon & !0x17) | 0x17)?;
            writes += 1;
        }
        const COLD_CONFIGS: [(u8, u8); 8] = [
            (INT_STS_MSK_REG1, 0x7F),
            (INT_STS_MSK_REG2, 0x03),
            (DCDC_UV_ACT_REG, 0x10),
            (BUCK1_CONFIG_REG, 0x19),
            (BUCK2_CONFIG_REG, 0x19),
            (BUCK3_CONFIG_REG, 0x02),
            (BUCK4_CONFIG_REG, 0x03),
            (IO_POL_REG, 0x06),
        ];
        for (reg, target) in COLD_CONFIGS {
            if bus.read_u8(ADDR, reg)? != target {
                bus.write_u8(ADDR, reg, target)?;
                writes += 1;
            }
        }
        Ok(writes)
    }
}

/// Silergy SYR827 (0x40, A72 cluster) and SYR828 (0x41, GPU) buck regulators.
pub mod syr82x {
    use super::I2cBus;
    use crate::{SocError, SocResult};

    pub const ADDR_SYR827: u8 = 0x40;
    pub const ADDR_SYR828: u8 = 0x41;
    pub const VSEL0: u8 = 0x00;
    pub const VSEL1: u8 = 0x01;
    pub const CONTROL: u8 = 0x02;
    pub const ID1: u8 = 0x03;
    pub const ID2: u8 = 0x04;
    pub const MONITOR: u8 = 0x05;
    pub const VSEL_BUCK_EN: u8 = 1 << 7;
    pub const VSEL_NSEL_MASK: u8 = 0x3F;
    pub const MIN_UV: u32 = 712_500;
    pub const STEP_UV: u32 = 12_500;

    /// `(ID1, ID2)`: vendor/die and revision.
    pub fn id(bus: &mut impl I2cBus, addr: u8) -> SocResult<(u8, u8)> {
        Ok((bus.read_u8(addr, ID1)?, bus.read_u8(addr, ID2)?))
    }

    /// The output voltage `vsel` (VSEL0 or VSEL1) selects, and whether the buck is on.
    pub fn voltage_uv(bus: &mut impl I2cBus, addr: u8, vsel: u8) -> SocResult<(u32, bool)> {
        if vsel > VSEL1 {
            return Err(SocError::InvalidArg);
        }
        let v = bus.read_u8(addr, vsel)?;
        Ok((MIN_UV + u32::from(v & VSEL_NSEL_MASK) * STEP_UV, v & VSEL_BUCK_EN != 0))
    }

    /// Sets the voltage of `vsel` to the lowest step at or above `uv`, within the caller's safe
    /// window, keeping the enable bit as it was.
    pub fn set_voltage_uv(bus: &mut impl I2cBus, addr: u8, vsel: u8, uv: u32, min_uv: u32, max_uv: u32) -> SocResult<u32> {
        let (sel, got) = voltage_selector(vsel, uv, min_uv, max_uv)?;
        bus.update_u8(addr, vsel, VSEL_NSEL_MASK, sel)?;
        Ok(got)
    }

    /// Sets the safe selector and enables the buck in one byte write, preserving mode bit 6.
    pub fn set_voltage_and_enable_uv(bus: &mut impl I2cBus, addr: u8, vsel: u8, uv: u32, min_uv: u32, max_uv: u32) -> SocResult<u32> {
        let (sel, got) = voltage_selector(vsel, uv, min_uv, max_uv)?;
        bus.update_u8(addr, vsel, VSEL_BUCK_EN | VSEL_NSEL_MASK, VSEL_BUCK_EN | sel)?;
        Ok(got)
    }

    fn voltage_selector(vsel: u8, uv: u32, min_uv: u32, max_uv: u32) -> SocResult<(u8, u32)> {
        if vsel > VSEL1 || uv < min_uv || uv > max_uv || uv < MIN_UV {
            return Err(SocError::InvalidArg);
        }
        let sel = (uv - MIN_UV).div_ceil(STEP_UV);
        if sel > u32::from(VSEL_NSEL_MASK) {
            return Err(SocError::InvalidArg);
        }
        let got = MIN_UV + sel * STEP_UV;
        if got > max_uv {
            return Err(SocError::InvalidArg);
        }
        Ok((sel as u8, got))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::{MockDevice, MockMmio, MockRegs};
    use std::collections::BTreeMap;
    use std::vec::Vec;

    /// An I2C bus with register-file targets, behind an RK3x controller at `I2C0_BASE`.
    #[derive(Default)]
    struct Bus {
        targets: BTreeMap<u8, [u8; 256]>,
        /// Optional W1C mask per `(target, reg)`: writing `b` clears `b & mask` instead of storing.
        w1c: BTreeMap<(u8, u8), u8>,
        /// Register pointer of the target being written, after the TX address phase.
        tx: Option<(u8, u8)>,
        rx_ptr: Option<(u8, u8)>,
        stops: u32,
        /// A STOP is asked for but never completes.
        stop_hangs: bool,
        /// A NAK shows up only once the STOP is asked for.
        late_nak: bool,
    }

    impl MockDevice for Bus {
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            let ipd = I2C0_BASE + IPD;
            match addr - I2C0_BASE {
                IPD => {
                    regs.set(ipd, regs.get(ipd) & !v);
                    return true;
                }
                CON => {
                    if v & CON_START != 0 {
                        regs.set(ipd, regs.get(ipd) | IPD_START);
                        self.tx = None;
                        self.rx_ptr = None;
                    }
                    if v & CON_STOP != 0 {
                        if !self.stop_hangs { regs.set(ipd, regs.get(ipd) | IPD_STOP); }
                        if self.late_nak { regs.set(ipd, regs.get(ipd) | IPD_NAKRCV); }
                        self.stops += 1;
                    }
                }
                MTXCNT => {
                    let n = v as usize;
                    let bytes: Vec<u8> = (0..n).map(|i| (regs.get(I2C0_BASE + TXDATA0 + (i / 4) as u64 * 4) >> ((i % 4) * 8)) as u8).collect();
                    let mut it = bytes.into_iter();
                    if self.tx.is_none() {
                        let to = it.next().unwrap();
                        let target = to >> 1;
                        if !self.targets.contains_key(&target) {
                            regs.set(ipd, regs.get(ipd) | IPD_NAKRCV);
                            return false;
                        }
                        if to & 1 != 0 {
                            self.rx_ptr = Some((target, 0));
                            regs.set(ipd, regs.get(ipd) | IPD_MBTF);
                            return false;
                        }
                        let reg = it.next().unwrap();
                        self.tx = Some((target, reg));
                    }
                    let (target, mut reg) = self.tx.unwrap();
                    for b in it {
                        if let Some(&mask) = self.w1c.get(&(target, reg)) {
                            let file = self.targets.get_mut(&target).unwrap();
                            file[reg as usize] &= !(b & mask);
                        } else {
                            self.targets.get_mut(&target).unwrap()[reg as usize] = b;
                        }
                        reg = reg.wrapping_add(1);
                    }
                    self.tx = Some((target, reg));
                    regs.set(ipd, regs.get(ipd) | IPD_MBTF);
                }
                MRXCNT => {
                    let (target, mut reg) = match self.rx_ptr {
                        Some(p) => p,
                        None => {
                            let mrxaddr = regs.get(I2C0_BASE + MRXADDR);
                            let con = regs.get(I2C0_BASE + CON);
                            if (con & (3 << 1)) == CON_MOD_TRX {
                                assert_eq!(mrxaddr & 1, 0, "CON_MOD_TRX MRXADDR bit 0 must be 0 (write phase)");
                            }
                            ((mrxaddr >> 1) as u8 & 0x7F, regs.get(I2C0_BASE + MRXRADDR) as u8)
                        }
                    };
                    let Some(file) = self.targets.get(&target) else {
                        regs.set(ipd, regs.get(ipd) | IPD_NAKRCV);
                        return false;
                    };
                    let mut words = [0u32; 8];
                    for i in 0..v as usize {
                        words[i / 4] |= u32::from(file[reg as usize]) << ((i % 4) * 8);
                        reg = reg.wrapping_add(1);
                    }
                    for (i, w) in words.iter().enumerate() {
                        regs.set(I2C0_BASE + RXDATA0 + i as u64 * 4, *w);
                    }
                    self.rx_ptr = Some((target, reg));
                    regs.set(ipd, regs.get(ipd) | IPD_MBRF);
                }
                _ => {}
            }
            false
        }
    }

    fn bus_with(targets: &[u8]) -> MockMmio<Bus> {
        let mut bus = Bus::default();
        for &t in targets {
            let mut file = [0u8; 256];
            for (i, b) in file.iter_mut().enumerate() {
                *b = i as u8 ^ 0x5A;
            }
            bus.targets.insert(t, file);
        }
        MockMmio::with_device(bus)
    }

    #[test]
    fn i2c_divisors_writes_reads_chunks_and_nak() {
        let (l, h) = clk_divisors(200_000_000, 400_000).unwrap();
        assert!(scl_rate(200_000_000, l, h) <= 400_000, "never faster than asked");
        assert_eq!((l, h), (33, 30), "400 kHz with 30 ns fall time: t_LOW=1360ns >= 1330ns");
        assert_eq!(l + h + 2, 65, "200 MHz / (8 * 65) = 384.6 kHz");
        assert!(l >= h, "low phase is the longer");
        let (l, h) = clk_divisors(200_000_000, 100_000).unwrap();
        assert_eq!(scl_rate(200_000_000, l, h), 100_000);
        assert!(clk_divisors(1_000_000, 400_000).is_err(), "input clock too slow");

        let m = bus_with(&[rk808::ADDR, 0x40]);
        let mut i2c = I2c::new(&m, I2C0_BASE);
        assert_eq!(i2c.init(200_000_000, 400_000), Ok(384_615));
        assert_eq!(m.get(I2C0_BASE + CLKDIV), (30 << 16) | 33, "CLKDIV = divh:divl");

        i2c.write_reg(0x40, 0x10, &[1, 2, 3]).unwrap();
        assert_eq!(&m.dev.borrow().targets[&0x40][0x10..0x13], &[1, 2, 3], "short write");
        assert_eq!(m.get(I2C0_BASE + CON), 0, "controller off after STOP");
        let long: Vec<u8> = (0..70).collect();
        i2c.write_reg(0x40, 0x80, &long).unwrap();
        assert_eq!(&m.dev.borrow().targets[&0x40][0x80..0x80 + 70], &long[..], "write over three phases");
        assert_eq!(m.writes_to(I2C0_BASE + MTXCNT), [5, 32, 32, 8], "30 data bytes ride with address + register, then 32, then 8");

        let mut buf = [0u8; 3];
        i2c.read_reg(0x40, 0x10, &mut buf).unwrap();
        assert_eq!(buf, [1, 2, 3], "read back");
        let mut big = [0u8; 70];
        i2c.read_reg(0x40, 0x80, &mut big).unwrap();
        assert_eq!(&big[..], &long[..], "read over three phases");
        assert_eq!(m.get(I2C0_BASE + MRXADDR), (0x40 << 1) | ADDR_VALID_LOW, "CON_MOD_TRX slave address has bit 0 = 0");
        let cons = m.writes_to(I2C0_BASE + CON);
        assert!(cons.contains(&(CON_EN | CON_MOD_RX | CON_LASTACK | CON_ACTACK)), "the last phase NAKs its last byte");

        let stops_before = m.dev.borrow().stops;
        assert_eq!(i2c.write_reg(0x22, 0, &[1]), Err(SocError::Nak), "absent target NAKs");
        assert_eq!(i2c.read_reg(0x22, 0, &mut buf), Err(SocError::Nak));
        assert_eq!(m.dev.borrow().stops, stops_before + 2, "a NAK still ends with STOP");
        assert_eq!(i2c.read_reg(0x80, 0, &mut buf), Err(SocError::InvalidArg), "8-bit address refused");
    }

    #[test]
    fn a_16_bit_register_address_goes_high_byte_first() {
        let m = bus_with(&[0x37]);
        let mut i2c = I2c::new(&m, I2C0_BASE);
        let mut buf = [0];
        assert_eq!(i2c.read_reg16(0x37, 0x03f0, &mut buf), Ok(()));
        assert_eq!(m.writes_to(I2C0_BASE + MRXADDR), [0x0100_006e]);
        assert_eq!(m.writes_to(I2C0_BASE + MRXRADDR), [0x0300_f003], "both bytes valid, 0x03 first");
        assert_eq!((m.writes_to(I2C0_BASE + MTXCNT), m.writes_to(I2C0_BASE + MRXCNT)), (Vec::new(), [1].to_vec()), "nothing is written to the target");
        assert_eq!(
            m.writes_to(I2C0_BASE + CON),
            [
                CON_EN | CON_MOD_TRX | CON_START | CON_ACTACK,
                CON_EN | CON_MOD_TRX | CON_LASTACK | CON_ACTACK,
                CON_EN | CON_STOP,
                0,
            ],
        );
        assert_eq!(i2c.read_reg16(0x22, 0x03f0, &mut buf), Err(SocError::Nak));
        assert_eq!(i2c.read_reg16(0x80, 0x03f0, &mut buf), Err(SocError::InvalidArg));
        assert_eq!(i2c.read_reg16(0x37, 0x03f0, &mut []), Err(SocError::InvalidArg));
    }

    #[test]
    fn a_stop_that_never_completes_fails_the_transfer() {
        let m = bus_with(&[0x40]);
        m.dev.borrow_mut().stop_hangs = true;
        let mut i2c = I2c::new(&m, I2C0_BASE).with_timeout_us(500);
        let mut buf = [0];
        assert_eq!(i2c.write_reg(0x40, 0x10, &[1]), Err(SocError::Timeout));
        assert_eq!(i2c.read_reg(0x40, 0x10, &mut buf), Err(SocError::Timeout));
        assert_eq!(i2c.write_plain(0x40, &[0x10, 2]), Err(SocError::Timeout));
        assert_eq!(i2c.read_plain(0x40, &mut buf), Err(SocError::Timeout));
        assert_eq!(i2c.read_plain(0x22, &mut buf), Err(SocError::Timeout), "told before the NAK");
        assert_eq!(i2c.read_reg(0x22, 0, &mut buf), Err(SocError::Timeout), "told before the NAK");
        assert_eq!(m.get(I2C0_BASE + CON), 0, "controller off");
        m.dev.borrow_mut().stop_hangs = false;
        assert_eq!(i2c.write_reg(0x40, 0x10, &[3]), Ok(()), "the next transfer starts afresh");
    }

    #[test]
    fn a_nak_seen_only_with_the_stop_fails_a_write_but_not_a_read() {
        let m = bus_with(&[0x40]);
        m.dev.borrow_mut().late_nak = true;
        let mut i2c = I2c::new(&m, I2C0_BASE).with_timeout_us(500);
        let mut buf = [0];
        assert_eq!(i2c.write_reg(0x40, 0x10, &[1]), Err(SocError::Nak));
        assert_eq!(i2c.write_plain(0x40, &[0x10, 2]), Err(SocError::Nak));
        assert_eq!(i2c.read_reg(0x40, 0x10, &mut buf), Ok(()), "the NAK that ends a read");
        assert_eq!(buf, [2]);
        assert_eq!(i2c.read_plain(0x40, &mut buf), Ok(()));
        assert_eq!(buf, [0x5A]);
        m.dev.borrow_mut().stop_hangs = true;
        assert_eq!(i2c.write_reg(0x40, 0x10, &[3]), Err(SocError::Timeout), "told before the NAK");
        assert_eq!(i2c.write_plain(0x40, &[0x10, 3]), Err(SocError::Timeout));
        *m.dev.borrow_mut() = Bus { targets: BTreeMap::from([(0x40, [0; 256])]), ..Bus::default() };
        assert_eq!(i2c.write_reg(0x40, 0x10, &[4]), Ok(()), "no NAK is left over");
    }

    #[test]
    fn i2c_preserves_con_timing_bits_across_transfers() {
        let m = bus_with(&[0x40]);
        m.set(I2C0_BASE + CON, 0x3500);
        let mut i2c = I2c::new(&m, I2C0_BASE);

        i2c.write_u8(0x40, 0x10, 0xAB).unwrap();
        assert_eq!(i2c.read_u8(0x40, 0x10), Ok(0xAB));
        assert_eq!(m.get(I2C0_BASE + CON), 0x3500, "inherited CON[15:8] timing bits preserved after STOP");
        let con_writes = m.writes_to(I2C0_BASE + CON);
        assert!(!con_writes.is_empty());
        assert!(
            con_writes.iter().all(|&v| (v & CON_TIMING_MASK) == 0x3500),
            "every CON write must preserve CON[15:8]: {:?}",
            con_writes
        );
    }

    #[test]
    fn rk808_verify_live_accepts_rk808_zero_id_and_rejects_invalid_bus() {
        let seed_valid = |m: &MockMmio<Bus>| {
            let mut dev = m.dev.borrow_mut();
            let pmic = dev.targets.get_mut(&rk808::ADDR).unwrap();
            pmic[rk808::ID_MSB as usize] = 0x00;
            pmic[rk808::ID_LSB as usize] = 0x00;
            pmic[rk808::DCDC_EN_REG as usize] = 0x6F;
            pmic[rk808::LDO_EN_REG as usize] = 0xFF; // all 8 LDOs on is valid
            pmic[rk808::BUCK1_ON_VSEL as usize] = 0xC0 | 15; // 900 mV, upper bits set
            pmic[rk808::BUCK2_ON_VSEL as usize] = 0x80 | 19; // 950 mV, upper bits set
        };

        let m = bus_with(&[rk808::ADDR]);
        seed_valid(&m);
        let mut i2c = I2c::new(&m, I2C0_BASE);
        assert_eq!(rk808::verify_live(&mut i2c), Ok(((0x00, 0x00), 900_000, 950_000)));

        // Revision nibble in ID_LSB[3:0] is still valid RK808.
        m.dev.borrow_mut().targets.get_mut(&rk808::ADDR).unwrap()[rk808::ID_LSB as usize] = 0x03;
        assert_eq!(rk808::verify_live(&mut i2c), Ok(((0x00, 0x03), 900_000, 950_000)));

        // Reject wrong chip ID (e.g. RK805 / RK818 / foreign device).
        {
            let mut dev = m.dev.borrow_mut();
            let pmic = dev.targets.get_mut(&rk808::ADDR).unwrap();
            pmic[rk808::ID_MSB as usize] = 0x80;
            pmic[rk808::ID_LSB as usize] = 0x50;
        }
        assert_eq!(rk808::verify_live(&mut i2c), Err(SocError::NoDevice));

        // Reject stuck-low all-zero bus.
        m.dev.borrow_mut().targets.get_mut(&rk808::ADDR).unwrap().fill(0x00);
        assert_eq!(rk808::verify_live(&mut i2c), Err(SocError::NoDevice));

        // Reject floating all-0xFF bus.
        m.dev.borrow_mut().targets.get_mut(&rk808::ADDR).unwrap().fill(0xFF);
        assert_eq!(rk808::verify_live(&mut i2c), Err(SocError::NoDevice));

        // Reject DCDC_EN == 0xFF (even with valid ID/LDO/BUCKs) and missing core buck (0x0B).
        seed_valid(&m);
        m.dev.borrow_mut().targets.get_mut(&rk808::ADDR).unwrap()[rk808::DCDC_EN_REG as usize] = 0xFF;
        assert_eq!(rk808::verify_live(&mut i2c), Err(SocError::NoDevice));
        m.dev.borrow_mut().targets.get_mut(&rk808::ADDR).unwrap()[rk808::DCDC_EN_REG as usize] = 0x0B;
        assert_eq!(rk808::verify_live(&mut i2c), Err(SocError::NoDevice));

        // Reject LDO_EN == 0x00.
        seed_valid(&m);
        m.dev.borrow_mut().targets.get_mut(&rk808::ADDR).unwrap()[rk808::LDO_EN_REG as usize] = 0x00;
        assert_eq!(rk808::verify_live(&mut i2c), Err(SocError::NoDevice));

        // Reject out-of-window BUCK1 and BUCK2 (sel=0 -> 712.5mV, sel=63 -> 1500mV).
        for &(reg, bad_sel) in &[
            (rk808::BUCK1_ON_VSEL, 0u8),
            (rk808::BUCK1_ON_VSEL, 63u8),
            (rk808::BUCK2_ON_VSEL, 0u8),
            (rk808::BUCK2_ON_VSEL, 63u8),
        ] {
            seed_valid(&m);
            m.dev.borrow_mut().targets.get_mut(&rk808::ADDR).unwrap()[reg as usize] = bad_sel;
            assert_eq!(rk808::verify_live(&mut i2c), Err(SocError::NoDevice));
        }

        // Absent RK808 NAKs cleanly.
        let m_empty = bus_with(&[]);
        let mut i2c_empty = I2c::new(&m_empty, I2C0_BASE);
        assert_eq!(rk808::verify_live(&mut i2c_empty), Err(SocError::Nak));
    }

    #[test]
    fn syr82x_set_voltage_and_enable_sets_bit7_and_preserves_mode_bit() {
        use syr82x::{ADDR_SYR828, VSEL0};
        let m = bus_with(&[ADDR_SYR828]);
        let mut bus = I2c::new(&m, I2C0_BASE);
        m.dev.borrow_mut().targets.get_mut(&ADDR_SYR828).unwrap()[0] = 0x7f;
        for uv in [700_000, 900_001, u32::MAX] {
            assert_eq!(syr82x::set_voltage_and_enable_uv(&mut bus, ADDR_SYR828, VSEL0, uv, 800_000, 900_001), Err(SocError::InvalidArg));
        }
        assert!(m.writes().is_empty(), "invalid voltages must not start a transaction");
        assert_eq!(syr82x::set_voltage_and_enable_uv(&mut bus, ADDR_SYR828, VSEL0, 800_000, 800_000, 900_000), Ok(800_000));
        assert_eq!(m.writes_to(I2C0_BASE + MTXCNT), [3], "one address/register/value write");
        assert_eq!(m.dev.borrow().targets[&ADDR_SYR828][0], 0xc7);
    }

    #[test]
    fn rk808_and_syr82x_helpers() {
        let m = bus_with(&[rk808::ADDR, syr82x::ADDR_SYR827]);
        let mut i2c = I2c::new(&m, I2C0_BASE);
        i2c.init(200_000_000, 400_000).unwrap();
        {
            let mut dev = m.dev.borrow_mut();
            let pmic = dev.targets.get_mut(&rk808::ADDR).unwrap();
            pmic[rk808::DCDC_EN_REG as usize] = 0b1011;
            pmic[rk808::LDO_EN_REG as usize] = 0b1000_0001;
            pmic[rk808::BUCK1_ON_VSEL as usize] = 0xC0 | 23; // 1.0 V, upper bits kept
            let syr = dev.targets.get_mut(&syr82x::ADDR_SYR827).unwrap();
            syr[syr82x::VSEL0 as usize] = 0x80 | 31;
            syr[syr82x::ID1 as usize] = 0x88;
            syr[syr82x::ID2 as usize] = 0x09;
        }
        assert_eq!(rk808::buck_enabled(&mut i2c, 1), Ok(true));
        assert_eq!(rk808::buck_enabled(&mut i2c, 3), Ok(false));
        assert_eq!(rk808::ldo_enabled(&mut i2c, 8), Ok(true));
        assert_eq!(rk808::buck_voltage_uv(&mut i2c, 1), Ok(1_000_000));
        assert_eq!(rk808::set_buck_voltage_uv(&mut i2c, 1, 1_100_000, 800_000, 1_350_000), Ok(1_100_000));
        assert_eq!(m.dev.borrow().targets[&rk808::ADDR][rk808::BUCK1_ON_VSEL as usize], 0xC0 | 31, "sel 31, upper bits kept");
        assert_eq!(rk808::set_buck_voltage_uv(&mut i2c, 1, 1_101_000, 800_000, 1_350_000), Ok(1_112_500), "rounded up a step");
        assert_eq!(rk808::set_buck_voltage_uv(&mut i2c, 1, 1_400_000, 800_000, 1_350_000), Err(SocError::InvalidArg), "outside the safe window");
        assert_eq!(rk808::set_buck_voltage_uv(&mut i2c, 3, 1_000_000, 800_000, 1_350_000), Err(SocError::InvalidArg), "BUCK3 is fixed");

        assert_eq!(syr82x::id(&mut i2c, syr82x::ADDR_SYR827), Ok((0x88, 0x09)));
        assert_eq!(syr82x::voltage_uv(&mut i2c, syr82x::ADDR_SYR827, syr82x::VSEL0), Ok((1_100_000, true)));
        assert_eq!(syr82x::set_voltage_uv(&mut i2c, syr82x::ADDR_SYR827, syr82x::VSEL0, 900_000, 800_000, 1_250_000), Ok(900_000));
        assert_eq!(m.dev.borrow().targets[&syr82x::ADDR_SYR827][0], 0x80 | 15, "enable kept, sel 15");
        assert_eq!(syr82x::voltage_uv(&mut i2c, syr82x::ADDR_SYR828, syr82x::VSEL0), Err(SocError::Nak), "the SYR828 is absent on this mock");
    }

    #[test]
    fn rk808_cold_init_updates_config_and_preserves_vsels() {
        let m = bus_with(&[rk808::ADDR]);
        let mut i2c = I2c::new(&m, I2C0_BASE);
        i2c.init(200_000_000, 400_000).unwrap();
        let vsel_snapshot: Vec<(u8, u8)> = (0x2Fu8..=0x4Au8)
            .filter(|&r| r != rk808::BUCK2_CONFIG_REG && r != rk808::BUCK3_CONFIG_REG && r != rk808::BUCK4_CONFIG_REG)
            .map(|r| (r, r ^ 0xA5))
            .collect();
        {
            let mut dev = m.dev.borrow_mut();
            dev.w1c.insert((rk808::ADDR, rk808::INT_STS_REG1), 0xFF);
            dev.w1c.insert((rk808::ADDR, rk808::INT_STS_REG2), 0xFF);
            let pmic = dev.targets.get_mut(&rk808::ADDR).unwrap();
            // Seed RO bits [7,6,5,3] (`PLUG_IN_STS` bit 6 = 1, bit 3 = 0 -> 0xE6) to verify RO bits are preserved and never trigger re-writes.
            pmic[rk808::VB_MON_REG as usize] = 0xE6;
            pmic[rk808::DCDC_EN_REG as usize] = 0x6F;
            pmic[rk808::LDO_EN_REG as usize] = 0xFF;
            pmic[rk808::DCDC_UV_ACT_REG as usize] = 0x1F;
            pmic[rk808::BUCK1_CONFIG_REG as usize] = 0x01;
            pmic[rk808::BUCK2_CONFIG_REG as usize] = 0x01;
            pmic[rk808::BUCK3_CONFIG_REG as usize] = 0x01;
            pmic[rk808::BUCK4_CONFIG_REG as usize] = 0x00;
            pmic[rk808::INT_STS_REG1 as usize] = 0x02;
            pmic[rk808::INT_STS_MSK_REG1 as usize] = 0x00;
            pmic[rk808::INT_STS_REG2 as usize] = 0x01;
            pmic[rk808::INT_STS_MSK_REG2 as usize] = 0x00;
            pmic[rk808::IO_POL_REG as usize] = 0x00;
            for &(r, v) in &vsel_snapshot {
                pmic[r as usize] = v;
            }
        }
        assert_eq!(rk808::init_dho924s_cold(&mut i2c), Ok(11));
        assert_eq!(rk808::init_dho924s_cold(&mut i2c), Ok(0), "second run is a warm no-op (even with RO bits set)");
        let dev = m.dev.borrow();
        let pmic = &dev.targets[&rk808::ADDR];
        assert_eq!(pmic[rk808::DCDC_EN_REG as usize], 0x6F);
        assert_eq!(pmic[rk808::LDO_EN_REG as usize], 0xFF);
        assert_eq!(pmic[rk808::VB_MON_REG as usize], 0xF7);
        assert_eq!(pmic[rk808::INT_STS_REG1 as usize], 0x00);
        assert_eq!(pmic[rk808::INT_STS_REG2 as usize], 0x00);
        assert_eq!(pmic[rk808::DCDC_UV_ACT_REG as usize], 0x10);
        assert_eq!(pmic[rk808::BUCK1_CONFIG_REG as usize], 0x19);
        assert_eq!(pmic[rk808::BUCK2_CONFIG_REG as usize], 0x19);
        assert_eq!(pmic[rk808::BUCK3_CONFIG_REG as usize], 0x02);
        assert_eq!(pmic[rk808::BUCK4_CONFIG_REG as usize], 0x03);
        assert_eq!(pmic[rk808::INT_STS_MSK_REG1 as usize], 0x7F);
        assert_eq!(pmic[rk808::INT_STS_MSK_REG2 as usize], 0x03);
        assert_eq!(pmic[rk808::IO_POL_REG as usize], 0x06);
        for &(r, v) in &vsel_snapshot {
            assert_eq!(pmic[r as usize], v, "VSEL register {:#x} must never be modified", r);
        }
    }
}

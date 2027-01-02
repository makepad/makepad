//! Synopsys DesignWare Mobile Storage Host (DW-MMC) as the RK3399's SDMMC controller, driving a
//! 4-bit SD card with PIO and qualified IDMAC reads, plus the Rockchip `PARM` partition table of the DHO900's
//! boot card and a `BlockDevice` over one partition of it.
//!
//! Card bring-up follows the SD Physical Layer Simplified Specification: CMD0, CMD8 (v2 card
//! check), ACMD41 until ready (CCS = high capacity), CMD2, CMD3 (RCA), CMD9 (CSD: capacity),
//! CMD7 (select), ACMD6 (4-bit bus), CMD16 for byte-addressed cards, then the transfer clock.
//! Reads and writes use CMD17/18 and CMD24/25 with the controller's auto-stop.
//!
//! Safety: the boot card holds the instrument's own system. `SdBlockDevice` writes only to a
//! partition named `makepad`; every other partition is read-only whatever the caller asks.

#![forbid(unsafe_code)]

mod high_speed;
mod idmac;
mod qualify;
pub mod sdio;
#[cfg(test)]
mod test_dma;
#[cfg(test)]
pub(crate) mod tests;

pub use high_speed::*;
pub use idmac::*;
pub use qualify::*;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE};

use crate::mmio::{poll_until, MmioSpace};
use crate::{SocError, SocResult};

pub const SDMMC_BASE: u64 = 0xFE32_0000;
pub const SECTOR: usize = 512;

pub const CTRL: u64 = 0x00;
pub const PWREN: u64 = 0x04;
pub const CLKDIV: u64 = 0x08;
pub const CLKSRC: u64 = 0x0C;
pub const CLKENA: u64 = 0x10;
pub const TMOUT: u64 = 0x14;
pub const CTYPE: u64 = 0x18;
pub const BLKSIZ: u64 = 0x1C;
pub const BYTCNT: u64 = 0x20;
pub const INTMASK: u64 = 0x24;
pub const CMDARG: u64 = 0x28;
pub const CMD: u64 = 0x2C;
pub const RESP0: u64 = 0x30;
pub const RESP1: u64 = 0x34;
pub const RESP2: u64 = 0x38;
pub const RESP3: u64 = 0x3C;
pub const MINTSTS: u64 = 0x40;
pub const RINTSTS: u64 = 0x44;
pub const STATUS: u64 = 0x48;
pub const FIFOTH: u64 = 0x4C;
pub const CDETECT: u64 = 0x50;
pub const WRTPRT: u64 = 0x54;
pub const TCBCNT: u64 = 0x5C;
pub const TBBCNT: u64 = 0x60;
pub const VERID: u64 = 0x6C;
pub const HCON: u64 = 0x70;
pub const UHS_REG: u64 = 0x74;
pub const RST_N: u64 = 0x78;
pub const BMOD: u64 = 0x80;
pub const DBADDR: u64 = 0x88;
pub const IDSTS: u64 = 0x8C;
pub const IDINTEN: u64 = 0x90;
/// The data FIFO (controllers from 2.40a on).
pub const DATA: u64 = 0x200;

pub const CTRL_RESET: u32 = 1 << 0;
pub const CTRL_FIFO_RESET: u32 = 1 << 1;
pub const CTRL_DMA_RESET: u32 = 1 << 2;
pub const CTRL_ALL_RESETS: u32 = CTRL_RESET | CTRL_FIFO_RESET | CTRL_DMA_RESET;
pub const SD_DS_HZ: u64 = 25_000_000;
pub const SD_HS_HZ: u64 = 50_000_000;
pub const CTRL_INT_ENABLE: u32 = 1 << 4;
pub const CTRL_DMA_ENABLE: u32 = 1 << 5;
pub const CTRL_USE_IDMAC: u32 = 1 << 25;

pub const CMD_START: u32 = 1 << 31;
pub const CMD_USE_HOLD_REG: u32 = 1 << 29;
pub const CMD_VOLT_SWITCH: u32 = 1 << 28;
pub const CMD_UPDATE_CLOCK_ONLY: u32 = 1 << 21;
pub const CMD_SEND_INIT: u32 = 1 << 15;
pub const CMD_STOP_ABORT: u32 = 1 << 14;
pub const CMD_WAIT_PRVDATA: u32 = 1 << 13;
pub const CMD_SEND_AUTO_STOP: u32 = 1 << 12;
pub const CMD_WRITE: u32 = 1 << 10;
pub const CMD_DATA_EXPECTED: u32 = 1 << 9;
pub const CMD_CHECK_CRC: u32 = 1 << 8;
pub const CMD_LONG_RESP: u32 = 1 << 7;
pub const CMD_RESP_EXPECTED: u32 = 1 << 6;

pub const INT_RE: u32 = 1 << 1;
pub const INT_CMD_DONE: u32 = 1 << 2;
pub const INT_DTO: u32 = 1 << 3;
pub const INT_TXDR: u32 = 1 << 4;
pub const INT_RXDR: u32 = 1 << 5;
pub const INT_RCRC: u32 = 1 << 6;
pub const INT_DCRC: u32 = 1 << 7;
pub const INT_RTO: u32 = 1 << 8;
pub const INT_DRTO: u32 = 1 << 9;
pub const INT_HTO: u32 = 1 << 10;
pub const INT_FRUN: u32 = 1 << 11;
pub const INT_HLE: u32 = 1 << 12;
pub const INT_SBE: u32 = 1 << 13;
pub const INT_ACD: u32 = 1 << 14;
pub const INT_EBE: u32 = 1 << 15;
/// The card interrupt of an SDIO card in slot 0.
pub const INT_SDIO: u32 = 1 << 16;
pub const INT_DATA_ERRORS: u32 = INT_DCRC | INT_DRTO | INT_HTO | INT_FRUN | INT_SBE | INT_EBE;

/// `CLKENA`: stops the card clock while the bus is idle.
pub const CLKENA_LOW_PWR: u32 = 1 << 16;
/// `UHS_REG`: the pads signal at 1.8 V.
pub const UHS_VOLT_1V8: u32 = 1 << 0;

pub const STATUS_FIFO_EMPTY: u32 = 1 << 2;
pub const STATUS_DATA_BUSY: u32 = 1 << 9;
/// The controller's own data side has not finished, whatever data line 0 shows.
pub const STATUS_DATA_MC_BUSY: u32 = 1 << 10;
pub fn status_fifo_count(status: u32) -> u32 {
    (status >> 17) & 0x1FFF
}

/// Words in the RK3399 SDMMC FIFO.
pub const FIFO_WORDS: u32 = 256;
/// Most sectors one command moves; longer requests are split (not refused).
pub const MAX_SECTORS_PER_CMD: usize = 1024;
pub const MAX_WRITE_SECTORS_PER_CMD: usize = 128;
const BUSY_PAUSE_US: core::ops::Range<u64> = 100..1_000;
const DATA_STALL_US: u64 = 1_000_000;
const WRITE_BUSY_TIMEOUT_US: u64 = 10_000_000;
const CMD_TIMEOUT_US: u64 = 100_000;
const DATA_TIMEOUT_US: u64 = 1_000_000;
const INIT_TIMEOUT_US: u64 = 1_000_000;

/// The response a command has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resp {
    None,
    R1,
    /// R1 then busy on DAT0.
    R1b,
    /// 136-bit CID/CSD.
    R2,
    /// OCR, no CRC.
    R3,
    R6,
    R7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Data {
    None,
    Read,
    Write,
}

/// The CMD register value for command `index`.
pub fn cmd_flags(index: u8, resp: Resp, data_read: Option<bool>, multi: bool) -> u32 {
    let mut f = CMD_START | CMD_USE_HOLD_REG | u32::from(index & 0x3F);
    match resp {
        Resp::None => {}
        Resp::R2 => f |= CMD_RESP_EXPECTED | CMD_LONG_RESP | CMD_CHECK_CRC,
        Resp::R3 => f |= CMD_RESP_EXPECTED,
        _ => f |= CMD_RESP_EXPECTED | CMD_CHECK_CRC,
    }
    if index == 0 {
        f |= CMD_SEND_INIT;
    }
    if index != 12 {
        f |= CMD_WAIT_PRVDATA;
    } else {
        f |= CMD_STOP_ABORT;
    }
    if let Some(read) = data_read {
        f |= CMD_DATA_EXPECTED;
        if !read {
            f |= CMD_WRITE;
        }
        if multi {
            f |= CMD_SEND_AUTO_STOP;
        }
    }
    f
}

/// `CLKDIV` for at most `hz` from the controller clock: the card clock is `ciu / (2 * div)`,
/// or `ciu` itself for 0.
pub fn clk_div(ciu_hz: u64, hz: u64) -> SocResult<u32> {
    if hz == 0 {
        return Err(SocError::InvalidArg);
    }
    if hz >= ciu_hz {
        return Ok(0);
    }
    let div = ciu_hz.div_ceil(2 * hz);
    u32::try_from(div).ok().filter(|&d| d <= 0xFF).ok_or(SocError::InvalidArg)
}

/// Card capacity in 512-byte sectors from its CSD (`csd` = bits 127..0).
pub fn csd_sectors(csd: u128) -> SocResult<u64> {
    let bits = |hi: u32, lo: u32| ((csd >> lo) & ((1u128 << (hi - lo + 1)) - 1)) as u64;
    match bits(127, 126) {
        0 => {
            let c_size = bits(73, 62);
            let mult = bits(49, 47);
            let read_bl_len = bits(83, 80);
            let bytes = (c_size + 1) << (mult + 2 + read_bl_len);
            Ok(bytes / SECTOR as u64)
        }
        1 => Ok((bits(69, 48) + 1) * 1024),
        _ => Err(SocError::Corrupt),
    }
}

/// What bring-up learned about the card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CardInfo {
    pub rca: u16,
    /// SDHC/SDXC: block-addressed.
    pub high_capacity: bool,
    pub v2: bool,
    pub sectors: u64,
    pub cid: u128,
    pub ccc: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferDiag {
    pub cmd: u8,
    pub lba: u64,
    pub len: usize,
    pub off: usize,
    pub rintsts: u32,
    pub status: u32,
    pub tcbcnt: u32,
    pub tbbcnt: u32,
    pub idsts: u32,
    pub dma: bool,
    pub card_hz: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SdStats {
    pub dma_chunks: u64,
    pub pio_chunks: u64,
    pub dma_writes: u64,
    pub faults: u64,
    pub dma_retired: u32,
    pub hs_demoted: u32,
    pub ri_missing: u64,
    pub last_fault: Option<TransferDiag>,
}

pub struct DwMmc<M: MmioSpace> {
    mmio: M,
    base: u64,
    ciu_hz: u64,
    pub card: Option<CardInfo>,
    pub last_error: Option<TransferDiag>,
    dma: Option<Box<dyn IdmacMemory + Send>>,
    stats: SdStats,
    pending_class: FaultClass,
    controller_poisoned: bool,
    /// A DMA write read back as written: only then are more trusted unread.
    dma_write_proven: bool,
}

impl<M: MmioSpace> DwMmc<M> {
    /// `ciu_hz` is the controller's card-interface clock as the CRU feeds it.
    pub fn new(mmio: M, base: u64, ciu_hz: u64) -> Self {
        Self { mmio, base, ciu_hz, card: None, last_error: None, dma: None,
            stats: SdStats::default(), pending_class: FaultClass::Bus, controller_poisoned: false, dma_write_proven: false }
    }

    fn r(&self, off: u64) -> u32 {
        self.mmio.read32(self.base + off)
    }
    fn w(&self, off: u64, v: u32) {
        self.mmio.write32(self.base + off, v)
    }

    pub fn set_ciu_hz(&mut self, hz: u64) { self.ciu_hz = hz; }
    pub fn ciu_hz(&self) -> u64 { self.ciu_hz }

    pub fn card_hz(&self) -> u64 {
        if self.r(CLKENA) & 1 == 0 { return 0; }
        let div = self.r(CLKDIV) & 0xFF;
        if div == 0 { self.ciu_hz } else { self.ciu_hz / (2 * u64::from(div)) }
    }

    pub fn stats(&self) -> SdStats { self.stats }

    pub fn fast_path_active(&self) -> bool {
        self.dma.is_some() || self.card_hz() > SD_DS_HZ
    }

    fn demote_clock(&mut self) -> SocResult<bool> {
        if self.controller_poisoned { return Err(SocError::Io); }
        if self.card_hz() <= SD_DS_HZ { return Ok(false); }
        if let Err(e) = self.set_clock(SD_DS_HZ) {
            // CLKENA/CLKDIV can already have changed without being latched by the CIU.
            self.controller_poisoned = true;
            return Err(e);
        }
        self.stats.hs_demoted += 1;
        Ok(true)
    }

    pub fn demote_to_baseline(&mut self) -> SocResult<bool> {
        let mut changed = false;
        if self.dma_attached() {
            self.retire_dma();
            changed = true;
        }
        if self.demote_clock()? { changed = true; }
        Ok(changed)
    }

    fn wait_cmd_taken(&self) -> SocResult<()> {
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(CMD) & CMD_START == 0)?;
        if self.r(RINTSTS) & INT_HLE != 0 {
            self.w(RINTSTS, INT_HLE);
            return Err(SocError::Io);
        }
        Ok(())
    }

    fn update_clock(&self) -> SocResult<()> {
        self.w(CMD, CMD_START | CMD_USE_HOLD_REG | CMD_UPDATE_CLOCK_ONLY | CMD_WAIT_PRVDATA);
        self.wait_cmd_taken()
    }

    pub fn disable_clock(&mut self) -> SocResult<()> {
        self.w(CLKENA, 0);
        self.update_clock()
    }

    /// Sets the card clock to at most `hz`; returns the rate reached.
    pub fn set_clock(&self, hz: u64) -> SocResult<u64> {
        let div = clk_div(self.ciu_hz, hz)?;
        self.w(CLKENA, 0);
        self.update_clock()?;
        self.w(CLKSRC, 0);
        self.w(CLKDIV, div);
        self.update_clock()?;
        self.w(CLKENA, 1);
        self.update_clock()?;
        Ok(if div == 0 { self.ciu_hz } else { self.ciu_hz / (2 * u64::from(div)) })
    }

    /// The card programs for up to seconds and no interrupt ends that: looks again after 100 us,
    /// then ever later, 1 ms at most.
    fn wait_not_busy(&self, timeout_us: u64) -> SocResult<()> {
        let start = self.mmio.now_us();
        let mut pause = BUSY_PAUSE_US.start;
        while self.r(STATUS) & STATUS_DATA_BUSY != 0 {
            if self.mmio.now_us().wrapping_sub(start) >= timeout_us { return Err(SocError::Timeout); }
            self.mmio.pause_us(pause);
            pause = (2 * pause).min(BUSY_PAUSE_US.end);
        }
        Ok(())
    }

    fn send(&self, index: u8, arg: u32, resp: Resp, data: Data, multi: bool) -> SocResult<[u32; 4]> {
        let data_read = match data {
            Data::None => None,
            Data::Read => Some(true),
            Data::Write => Some(false),
        };
        self.w(RINTSTS, 0xFFFF_FFFF);
        self.w(CMDARG, arg);
        self.w(CMD, cmd_flags(index, resp, data_read, multi));
        self.wait_cmd_taken()?;
        let mut st = 0;
        poll_until(&self.mmio, CMD_TIMEOUT_US, || {
            st = self.r(RINTSTS);
            st & (INT_CMD_DONE | INT_RTO | INT_RE) != 0
        })?;
        if st & INT_RTO != 0 {
            self.w(RINTSTS, INT_RTO | INT_CMD_DONE);
            return Err(SocError::Timeout);
        }
        if st & INT_RE != 0 || (st & INT_RCRC != 0 && resp != Resp::R3) {
            self.w(RINTSTS, INT_RE | INT_RCRC | INT_CMD_DONE);
            return Err(SocError::Crc);
        }
        self.w(RINTSTS, INT_CMD_DONE);
        let r = [self.r(RESP0), self.r(RESP1), self.r(RESP2), self.r(RESP3)];
        if resp == Resp::R1b {
            self.wait_not_busy(DATA_TIMEOUT_US)?;
        }
        Ok(r)
    }

    fn app_cmd(&self, rca: u16, index: u8, arg: u32, resp: Resp) -> SocResult<[u32; 4]> {
        self.send(55, u32::from(rca) << 16, Resp::R1, Data::None, false)?;
        self.send(index, arg, resp, Data::None, false)
    }

    /// Resets the controller, powers the card and brings it to the transfer state at up to
    /// `transfer_hz` on a 4-bit bus.
    pub fn init_card(&mut self, transfer_hz: u64) -> SocResult<CardInfo> {
        self.card = None;
        self.w(PWREN, 1);
        self.mmio.delay_us(1_000);
        self.reset_controller()?;
        self.w(INTMASK, 0);
        self.w(TMOUT, 0xFFFF_FFFF);
        self.w(FIFOTH, (2 << 28) | ((FIFO_WORDS / 2 - 1) << 16) | (FIFO_WORDS / 2));
        self.w(CTYPE, 0);
        if self.r(CDETECT) & 1 != 0 {
            return Err(SocError::NoDevice);
        }
        self.set_clock(400_000)?;
        self.mmio.delay_us(1_000); // 74 clocks before the first command, with room to spare

        self.send(0, 0, Resp::None, Data::None, false)?;
        let v2 = match self.send(8, 0x1AA, Resp::R7, Data::None, false) {
            Ok(r) if r[0] & 0xFFF == 0x1AA => true,
            Ok(_) => return Err(SocError::Io),
            Err(SocError::Timeout) => false,
            Err(e) => return Err(e),
        };
        let ocr_arg = 0x00FF_8000 | if v2 { 1 << 30 } else { 0 };
        let start = self.mmio.now_us();
        let ocr = loop {
            let r = self.app_cmd(0, 41, ocr_arg, Resp::R3)?;
            if r[0] & (1 << 31) != 0 {
                break r[0];
            }
            if self.mmio.now_us().wrapping_sub(start) > INIT_TIMEOUT_US {
                return Err(SocError::Timeout);
            }
            self.mmio.delay_us(10_000);
        };
        let high_capacity = ocr & (1 << 30) != 0;
        let cid = self.send(2, 0, Resp::R2, Data::None, false)?;
        let rca = (self.send(3, 0, Resp::R6, Data::None, false)?[0] >> 16) as u16;
        let csd = self.send(9, u32::from(rca) << 16, Resp::R2, Data::None, false)?;
        let join = |r: [u32; 4]| (u128::from(r[3]) << 96) | (u128::from(r[2]) << 64) | (u128::from(r[1]) << 32) | u128::from(r[0]);
        let sectors = csd_sectors(join(csd))?;
        self.send(7, u32::from(rca) << 16, Resp::R1b, Data::None, false)?;
        self.app_cmd(rca, 6, 2, Resp::R1)?;
        self.w(CTYPE, 1);
        if !high_capacity {
            self.send(16, SECTOR as u32, Resp::R1, Data::None, false)?;
        }
        self.set_clock(transfer_hz)?;
        let info = CardInfo { rca, high_capacity, v2, sectors, cid: join(cid), ccc: ((join(csd) >> 84) & 0xFFF) as u16 };
        self.card = Some(info);
        Ok(info)
    }

    fn pio_mode(&self) -> SocResult<()> {
        if self.controller_poisoned || self.r(CTRL) & (CTRL_USE_IDMAC | CTRL_DMA_ENABLE | CTRL_ALL_RESETS) != 0
            || self.r(BMOD) & (BMOD_DE | BMOD_SWR) != 0 || !self.idmac_idle() {
            return Err(SocError::Io);
        }
        Ok(())
    }

    fn prepare_data(&self, bytes: usize, blksz: u32, busy_timeout: u64) -> SocResult<()> {
        self.wait_not_busy(busy_timeout)?;
        self.w(CTRL, self.r(CTRL) | CTRL_FIFO_RESET);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(CTRL) & CTRL_FIFO_RESET == 0)?;
        self.w(BLKSIZ, blksz);
        self.w(BYTCNT, bytes as u32);
        Ok(())
    }

    fn card_addr(&self, lba: u64) -> SocResult<u32> {
        let card = self.card.ok_or(SocError::NoDevice)?;
        let a = if card.high_capacity { lba } else { lba * SECTOR as u64 };
        u32::try_from(a).map_err(|_| SocError::InvalidArg)
    }

    fn data_error(st: u32) -> Option<SocError> {
        if st & INT_DCRC != 0 {
            Some(SocError::Crc)
        } else if st & (INT_DRTO | INT_HTO) != 0 {
            Some(SocError::Timeout)
        } else if st & INT_DATA_ERRORS != 0 {
            Some(SocError::Io)
        } else {
            None
        }
    }

    fn check_range(&self, lba: u64, len: usize) -> SocResult<()> {
        let card = self.card.ok_or(SocError::NoDevice)?;
        if len == 0 || len % SECTOR != 0 || lba.checked_add((len / SECTOR) as u64).is_none_or(|end| end > card.sectors) {
            return Err(SocError::InvalidArg);
        }
        Ok(())
    }

    /// Reads the full Rockchip parameter text, which spans sectors on stock cards.
    pub fn read_parm_table(&mut self) -> SocResult<ParmTable> {
        let mut buf = [0; dho900_card::PARM_READ_BYTES];
        self.read_sectors(dho900_card::PARM_LBA, &mut buf)?;
        ParmTable::parse(&buf, dho900_card::PARM_LBA)
    }

    fn record_fault(&mut self, cmd: u8, lba: u64, len: usize, off: usize, dma: bool) {
        let diag = TransferDiag { cmd, lba, len, off, rintsts: self.r(RINTSTS),
            status: self.r(STATUS), tcbcnt: self.r(TCBCNT), tbbcnt: self.r(TBBCNT),
            idsts: self.r(IDSTS), dma, card_hz: self.card_hz() };
        self.last_error = Some(diag);
        self.stats.last_fault = Some(diag);
        self.stats.faults += 1;
    }

    fn retry_chunk(&mut self, cmd: u8, lba: u64, len: usize,
        mut transfer: impl FnMut(&mut Self, &mut usize) -> SocResult<()>) -> SocResult<()> {
        for attempt in 1..=3 {
            self.pio_mode()?;
            let mut off = 0;
            let dma_used = self.dma.is_some() && matches!(cmd, 17 | 18 | 24 | 25);
            match transfer(self, &mut off) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    self.record_fault(cmd, lba, len, off, dma_used);
                    if dma_used {
                        if self.idmac_abort().is_err() {
                            self.retire_dma();
                            self.reset_controller()?;
                        } else if self.pending_class == FaultClass::Engine || attempt >= 2 {
                            self.retire_dma();
                        }
                    }
                    self.pending_class = FaultClass::Bus;
                    self.recover()?;
                    self.demote_clock()?;
                    if attempt == 3 { return Err(e); }
                }
            }
        }
        unreachable!()
    }

    /// Reads whole sectors from `lba` on.
    pub fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> SocResult<()> {
        self.last_error = None;
        self.check_range(lba, buf.len())?;
        for (i, chunk) in buf.chunks_mut(MAX_SECTORS_PER_CMD * SECTOR).enumerate() {
            let at = lba + (i * MAX_SECTORS_PER_CMD) as u64;
            let cmd = if chunk.len() > SECTOR { 18 } else { 17 };
            self.retry_chunk(cmd, at, chunk.len(), |s, off| s.read_chunk_any(cmd, at, chunk, off))?;
        }
        Ok(())
    }

    fn read_chunk_any(&mut self, cmd: u8, lba: u64, buf: &mut [u8], off: &mut usize) -> SocResult<()> {
        if self.dma.is_some() {
            self.read_chunk_dma(cmd, lba, buf, off).map_err(|fail| {
                self.pending_class = fail.class;
                fail.err
            })?;
            self.stats.dma_chunks += 1;
        } else {
            self.read_chunk(cmd, lba, buf, off)?;
            self.stats.pio_chunks += 1;
        }
        Ok(())
    }

    fn read_chunk(&self, cmd: u8, lba: u64, buf: &mut [u8], off: &mut usize) -> SocResult<()> {
        self.pio_read(cmd, self.card_addr(lba)?, SECTOR as u32, buf, off)
    }

    pub(super) fn pio_read(&self, cmd: u8, arg: u32, blksz: u32, buf: &mut [u8], off: &mut usize) -> SocResult<()> {
        self.prepare_data(buf.len(), blksz, DATA_TIMEOUT_US)?;
        self.send(cmd, arg, Resp::R1, Data::Read, buf.len() > blksz as usize)?;
        let mut last_progress = self.mmio.now_us();
        loop {
            let st = self.r(RINTSTS);
            if let Some(e) = Self::data_error(st) { return Err(e); }
            if st & (INT_RXDR | INT_DTO) != 0 {
                let count = status_fifo_count(self.r(STATUS)) as usize;
                if count > (buf.len() - *off) / 4 { return Err(SocError::Io); }
                for word in buf[*off..][..count * 4].chunks_exact_mut(4) {
                    word.copy_from_slice(&self.r(DATA).to_le_bytes());
                }
                *off += count * 4;
                self.w(RINTSTS, INT_RXDR);
                if st & INT_DTO != 0 && *off == buf.len() {
                    self.w(RINTSTS, INT_DTO | INT_ACD);
                    return Ok(());
                }
                if count != 0 {
                    last_progress = self.mmio.now_us();
                    continue;
                }
            }
            if self.mmio.now_us().wrapping_sub(last_progress) > DATA_STALL_US { return Err(SocError::Timeout); }
            self.mmio.delay_us(1);
        }
    }

    /// Writes whole sectors from `lba` on and waits until the card has programmed them.
    pub fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> SocResult<()> {
        self.last_error = None;
        self.check_range(lba, buf.len())?;
        for (i, chunk) in buf.chunks(MAX_WRITE_SECTORS_PER_CMD * SECTOR).enumerate() {
            let at = lba + (i * MAX_WRITE_SECTORS_PER_CMD) as u64;
            let cmd = if chunk.len() > SECTOR { 25 } else { 24 };
            self.retry_chunk(cmd, at, chunk.len(), |s, off| s.write_chunk_any(cmd, at, chunk, off))?;
        }
        Ok(())
    }

    fn write_chunk_any(&mut self, cmd: u8, lba: u64, buf: &[u8], off: &mut usize) -> SocResult<()> {
        if self.dma.is_some() {
            self.write_chunk_dma(cmd, lba, buf, off).map_err(|fail| {
                self.pending_class = fail.class;
                fail.err
            })?;
            self.stats.dma_writes += 1;
        } else {
            self.write_chunk(cmd, lba, buf, off)?;
        }
        Ok(())
    }

    fn write_chunk(&self, cmd: u8, lba: u64, buf: &[u8], off: &mut usize) -> SocResult<()> {
        self.prepare_data(buf.len(), SECTOR as u32, WRITE_BUSY_TIMEOUT_US)?;
        self.send(cmd, self.card_addr(lba)?, Resp::R1, Data::Write, buf.len() > SECTOR)?;
        let mut last_progress = self.mmio.now_us();
        loop {
            let st = self.r(RINTSTS);
            if let Some(e) = Self::data_error(st) { return Err(e); }
            if *off < buf.len() && st & INT_TXDR != 0 {
                let room = FIFO_WORDS.saturating_sub(status_fifo_count(self.r(STATUS))) as usize;
                let wrote = room.min((buf.len() - *off) / 4);
                for word in buf[*off..][..wrote * 4].chunks_exact(4) {
                    self.w(DATA, u32::from_le_bytes(word.try_into().unwrap()));
                }
                *off += wrote * 4;
                self.w(RINTSTS, INT_TXDR);
                if wrote != 0 {
                    last_progress = self.mmio.now_us();
                    continue;
                }
            }
            if *off == buf.len() && st & INT_DTO != 0 {
                self.w(RINTSTS, INT_DTO | INT_ACD);
                return self.wait_not_busy(WRITE_BUSY_TIMEOUT_US);
            }
            if self.mmio.now_us().wrapping_sub(last_progress) > WRITE_BUSY_TIMEOUT_US { return Err(SocError::Timeout); }
            self.mmio.delay_us(1);
        }
    }

    /// After a failed transfer: stop the card's data phase and empty the FIFO.
    fn recover(&self) -> SocResult<()> {
        self.pio_mode()?;
        let _ = self.send(12, 0, Resp::R1b, Data::None, false);
        self.w(CTRL, self.r(CTRL) | CTRL_FIFO_RESET);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(CTRL) & CTRL_FIFO_RESET == 0)?;
        self.w(RINTSTS, 0xFFFF_FFFF);
        Ok(())
    }
}

// --- Rockchip PARM partition table ----------------------------------------------------------

/// Where the DHO900 card keeps its `PARM` block, and the stock partitions on it (512-byte
/// sectors from the start of the card).
pub mod dho900_card {
    pub const PARM_LBA: u64 = 8192;
    pub const PARM_READ_SECTORS: usize = 16;
    pub const PARM_READ_BYTES: usize = PARM_READ_SECTORS * 512;
    pub const MISC_LBA: u64 = 32768;
    pub const MISC_SECTORS: u64 = 0x2000;
    pub const BOOT_LBA: u64 = 122_880;
    pub const BOOT_SECTORS: u64 = 0x1_0000;
    pub const RECOVERY_LBA: u64 = 188_416;
    pub const RECOVERY_SECTORS: u64 = 0x2_0000;
    pub const BACKUP_LBA: u64 = 319_488;
    pub const BACKUP_SECTORS: u64 = 0x3_8000;
    pub const USERDATA_LBA: u64 = 6_299_648;
    /// OOS data, named by the kernel command line rather than `PARM`.
    pub const OOSDATA_LBA: u64 = 516_096;
    pub const RIGOL_LBA: u64 = 5_047_360;
    /// The only partition MakepadOS ever writes.
    pub const MAKEPAD_PARTITION: &str = "makepad";
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParmPartition {
    pub name: String,
    /// First sector, from the start of the card.
    pub lba: u64,
    /// `None`: grows to the end of the card.
    pub sectors: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParmTable {
    pub parts: Vec<ParmPartition>,
}

fn parse_num(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

impl ParmTable {
    /// Parses the `PARM` block read from `base_lba`: `"PARM"`, a little-endian text length,
    /// then `KEY:value` lines, one of them `CMDLINE: ... mtdparts=<dev>:<size>@<offset>(<name>),...`
    /// with sizes and offsets in sectors relative to `base_lba` (`-` as a size: to the end).
    pub fn parse(block: &[u8], base_lba: u64) -> SocResult<Self> {
        if block.len() < 8 || &block[..4] != b"PARM" {
            return Err(SocError::Corrupt);
        }
        let len = u32::from_le_bytes([block[4], block[5], block[6], block[7]]) as usize;
        let text = block[8..].get(..len).ok_or(SocError::Corrupt)?;
        let text = core::str::from_utf8(text).map_err(|_| SocError::Corrupt)?;
        let at = text.find("mtdparts=").ok_or(SocError::Corrupt)?;
        let list = &text[at + "mtdparts=".len()..];
        let list = list.split(|c: char| c.is_whitespace()).next().unwrap_or("");
        let (_, list) = list.split_once(':').ok_or(SocError::Corrupt)?;
        let mut parts = Vec::new();
        for entry in list.split(',') {
            let (geom, rest) = entry.split_once('(').ok_or(SocError::Corrupt)?;
            let name = rest.split_once(')').ok_or(SocError::Corrupt)?.0;
            let name = name.split(':').next().unwrap_or(name);
            let (size, off) = geom.split_once('@').ok_or(SocError::Corrupt)?;
            let sectors = if size.trim() == "-" { None } else { Some(parse_num(size).ok_or(SocError::Corrupt)?) };
            let lba = base_lba.checked_add(parse_num(off).ok_or(SocError::Corrupt)?).ok_or(SocError::Corrupt)?;
            if name.is_empty() || sectors.is_some_and(|s| lba.checked_add(s).is_none()) {
                return Err(SocError::Corrupt);
            }
            parts.push(ParmPartition { name: String::from(name), lba, sectors });
        }
        // Partitions must not overlap: the table is the map of what may be written where.
        for (i, a) in parts.iter().enumerate() {
            for b in &parts[i + 1..] {
                let a_end = a.sectors.map_or(u64::MAX, |s| a.lba + s);
                let b_end = b.sectors.map_or(u64::MAX, |s| b.lba + s);
                if a.lba < b_end && b.lba < a_end {
                    return Err(SocError::Corrupt);
                }
            }
        }
        Ok(Self { parts })
    }

    pub fn find(&self, name: &str) -> Option<&ParmPartition> {
        self.parts.iter().find(|p| p.name == name)
    }

    /// Checks the stock DHO900 layout: `misc`, `boot` and `recovery` where the stock loader
    /// expects them, and `rigol` (when listed) at its stock start. Anything else means this is
    /// not the card it is assumed to be, and nothing on it may be written.
    pub fn verify_dho900(&self) -> SocResult<()> {
        use dho900_card::*;
        for (name, lba, sectors) in [("misc", MISC_LBA, MISC_SECTORS), ("boot", BOOT_LBA, BOOT_SECTORS), ("recovery", RECOVERY_LBA, RECOVERY_SECTORS)] {
            let p = self.find(name).ok_or(SocError::Corrupt)?;
            if p.lba != lba || p.sectors != Some(sectors) {
                return Err(SocError::Corrupt);
            }
        }
        if let Some(p) = self.find("rigol") {
            if p.lba != RIGOL_LBA {
                return Err(SocError::Corrupt);
            }
        }
        Ok(())
    }
}

/// One partition of the card as a store `BlockDevice` (4 KiB blocks of 8 sectors).
pub struct SdBlockDevice<M: MmioSpace> {
    pub host: DwMmc<M>,
    first_lba: u64,
    sectors: u64,
    writable: bool,
}

impl<M: MmioSpace> SdBlockDevice<M> {
    /// The partition `name` of `table`. Writes are allowed only when `allow_write` is set and
    /// the partition is `dho900_card::MAKEPAD_PARTITION`.
    pub fn open(host: DwMmc<M>, table: &ParmTable, name: &str, allow_write: bool) -> SocResult<Self> {
        let card = host.card.ok_or(SocError::NoDevice)?;
        let p = table.find(name).ok_or(SocError::NoDevice)?;
        let sectors = p.sectors.unwrap_or(card.sectors.saturating_sub(p.lba));
        if p.lba.checked_add(sectors).is_none_or(|end| end > card.sectors) || sectors == 0 {
            return Err(SocError::InvalidArg);
        }
        let writable = allow_write && name == dho900_card::MAKEPAD_PARTITION;
        Ok(Self { host, first_lba: p.lba, sectors, writable })
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Inclusive-start, exclusive-end 512-byte sector LBA range of this partition on the SD card.
    pub fn lba_range(&self) -> (u64, u64) {
        (self.first_lba, self.first_lba + self.sectors)
    }
}

const SECTORS_PER_BLOCK: u64 = (STORE_BLOCK_SIZE / SECTOR) as u64;

impl<M: MmioSpace> BlockDevice for SdBlockDevice<M> {
    fn block_count(&self) -> u64 {
        self.sectors / SECTORS_PER_BLOCK
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let blocks = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start_block.checked_add(blocks).is_none_or(|e| e > self.block_count()) {
            return Err(HalError::InvalidArg);
        }
        if buf.is_empty() {
            return Ok(());
        }
        Ok(self.host.read_sectors(self.first_lba + start_block * SECTORS_PER_BLOCK, buf)?)
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        if !self.writable {
            return Err(HalError::Unsupported);
        }
        let blocks = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start_block.checked_add(blocks).is_none_or(|e| e > self.block_count()) {
            return Err(HalError::InvalidArg);
        }
        if buf.is_empty() {
            return Ok(());
        }
        Ok(self.host.write_sectors(self.first_lba + start_block * SECTORS_PER_BLOCK, buf)?)
    }
    fn flush(&mut self) -> Result<(), HalError> {
        // A write returns once the card has left its busy state: nothing is cached here.
        Ok(())
    }
}

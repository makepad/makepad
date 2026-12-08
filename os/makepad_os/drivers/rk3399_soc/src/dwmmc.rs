//! Synopsys DesignWare Mobile Storage Host (DW-MMC) as the RK3399's SDMMC controller, driving a
//! 4-bit SD card in polled PIO mode, plus the Rockchip `PARM` partition table of the DHO900's
//! boot card and a `BlockDevice` over one partition of it.
//!
//! Card bring-up follows the SD Physical Layer Simplified Specification: CMD0, CMD8 (v2 card
//! check), ACMD41 until ready (CCS = high capacity), CMD2, CMD3 (RCA), CMD9 (CSD: capacity),
//! CMD7 (select), ACMD6 (4-bit bus), CMD16 for byte-addressed cards, then the transfer clock.
//! Reads and writes use CMD17/18 and CMD24/25 with the controller's auto-stop.
//!
//! Safety: the boot card holds the instrument's own system. `SdBlockDevice` writes only to a
//! partition named `makepad`; every other partition is read-only whatever the caller asks.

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
pub const CTRL_USE_IDMAC: u32 = 1 << 25;

pub const CMD_START: u32 = 1 << 31;
pub const CMD_USE_HOLD_REG: u32 = 1 << 29;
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
pub const INT_DATA_ERRORS: u32 = INT_DCRC | INT_DRTO | INT_HTO | INT_FRUN | INT_SBE | INT_EBE;

pub const STATUS_FIFO_EMPTY: u32 = 1 << 2;
pub const STATUS_DATA_BUSY: u32 = 1 << 9;
pub fn status_fifo_count(status: u32) -> u32 {
    (status >> 17) & 0x1FFF
}

/// Words in the RK3399 SDMMC FIFO.
pub const FIFO_WORDS: u32 = 256;
/// Most sectors one command moves; longer requests are split (not refused).
pub const MAX_SECTORS_PER_CMD: usize = 1024;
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
}

pub struct DwMmc<M: MmioSpace> {
    mmio: M,
    base: u64,
    ciu_hz: u64,
    pub card: Option<CardInfo>,
}

impl<M: MmioSpace> DwMmc<M> {
    /// `ciu_hz` is the controller's card-interface clock as the CRU feeds it.
    pub fn new(mmio: M, base: u64, ciu_hz: u64) -> Self {
        Self { mmio, base, ciu_hz, card: None }
    }

    fn r(&self, off: u64) -> u32 {
        self.mmio.read32(self.base + off)
    }
    fn w(&self, off: u64, v: u32) {
        self.mmio.write32(self.base + off, v)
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

    fn wait_not_busy(&self, timeout_us: u64) -> SocResult<()> {
        poll_until(&self.mmio, timeout_us, || self.r(STATUS) & STATUS_DATA_BUSY == 0)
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
        self.w(CTRL, CTRL_ALL_RESETS);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(CTRL) & CTRL_ALL_RESETS == 0)?;
        self.w(RINTSTS, 0xFFFF_FFFF);
        self.w(INTMASK, 0);
        self.w(TMOUT, 0xFFFF_FFFF);
        self.w(FIFOTH, (2 << 28) | ((FIFO_WORDS / 2 - 1) << 16) | (FIFO_WORDS / 2));
        self.w(BMOD, 0);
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
        let info = CardInfo { rca, high_capacity, v2, sectors, cid: join(cid) };
        self.card = Some(info);
        Ok(info)
    }

    fn prepare_data(&self, bytes: usize) -> SocResult<()> {
        self.wait_not_busy(DATA_TIMEOUT_US)?;
        self.w(CTRL, self.r(CTRL) | CTRL_FIFO_RESET);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(CTRL) & CTRL_FIFO_RESET == 0)?;
        self.w(BLKSIZ, SECTOR as u32);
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

    /// Reads whole sectors from `lba` on.
    pub fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> SocResult<()> {
        self.check_range(lba, buf.len())?;
        for (i, chunk) in buf.chunks_mut(MAX_SECTORS_PER_CMD * SECTOR).enumerate() {
            let at = lba + (i * MAX_SECTORS_PER_CMD) as u64;
            if let Err(e) = self.read_chunk(at, chunk) {
                self.recover();
                return Err(e);
            }
        }
        Ok(())
    }

    fn read_chunk(&self, lba: u64, buf: &mut [u8]) -> SocResult<()> {
        let multi = buf.len() > SECTOR;
        self.prepare_data(buf.len())?;
        self.send(if multi { 18 } else { 17 }, self.card_addr(lba)?, Resp::R1, Data::Read, multi)?;
        let mut off = 0;
        let start = self.mmio.now_us();
        loop {
            let st = self.r(RINTSTS);
            if let Some(e) = Self::data_error(st) {
                return Err(e);
            }
            if st & (INT_RXDR | INT_DTO) != 0 {
                let count = status_fifo_count(self.r(STATUS)) as usize;
                for _ in 0..count {
                    let word = self.r(DATA).to_le_bytes();
                    let n = (buf.len() - off).min(4);
                    buf[off..off + n].copy_from_slice(&word[..n]);
                    off += n;
                }
                self.w(RINTSTS, INT_RXDR);
                if st & INT_DTO != 0 && off >= buf.len() {
                    self.w(RINTSTS, INT_DTO | INT_ACD);
                    return Ok(());
                }
                if count > 0 {
                    continue;
                }
            }
            if self.mmio.now_us().wrapping_sub(start) > DATA_TIMEOUT_US {
                return Err(SocError::Timeout);
            }
            self.mmio.delay_us(1);
        }
    }

    /// Writes whole sectors from `lba` on and waits until the card has programmed them.
    pub fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> SocResult<()> {
        self.check_range(lba, buf.len())?;
        for (i, chunk) in buf.chunks(MAX_SECTORS_PER_CMD * SECTOR).enumerate() {
            let at = lba + (i * MAX_SECTORS_PER_CMD) as u64;
            if let Err(e) = self.write_chunk(at, chunk) {
                self.recover();
                return Err(e);
            }
        }
        Ok(())
    }

    fn write_chunk(&self, lba: u64, buf: &[u8]) -> SocResult<()> {
        let multi = buf.len() > SECTOR;
        self.prepare_data(buf.len())?;
        self.send(if multi { 25 } else { 24 }, self.card_addr(lba)?, Resp::R1, Data::Write, multi)?;
        let mut off = 0;
        let start = self.mmio.now_us();
        loop {
            let st = self.r(RINTSTS);
            if let Some(e) = Self::data_error(st) {
                return Err(e);
            }
            if off < buf.len() && st & INT_TXDR != 0 {
                let room = FIFO_WORDS.saturating_sub(status_fifo_count(self.r(STATUS))) as usize;
                for _ in 0..room {
                    if off >= buf.len() {
                        break;
                    }
                    let mut word = [0u8; 4];
                    let n = (buf.len() - off).min(4);
                    word[..n].copy_from_slice(&buf[off..off + n]);
                    self.w(DATA, u32::from_le_bytes(word));
                    off += n;
                }
                self.w(RINTSTS, INT_TXDR);
                continue;
            }
            if off >= buf.len() && st & INT_DTO != 0 {
                self.w(RINTSTS, INT_DTO | INT_ACD);
                return self.wait_not_busy(DATA_TIMEOUT_US);
            }
            if self.mmio.now_us().wrapping_sub(start) > DATA_TIMEOUT_US {
                return Err(SocError::Timeout);
            }
            self.mmio.delay_us(1);
        }
    }

    /// After a failed transfer: stop the card's data phase and empty the FIFO.
    fn recover(&self) {
        let _ = self.send(12, 0, Resp::R1b, Data::None, false);
        self.w(CTRL, self.r(CTRL) | CTRL_FIFO_RESET);
        let _ = poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(CTRL) & CTRL_FIFO_RESET == 0);
        self.w(RINTSTS, 0xFFFF_FFFF);
    }
}

// --- IDMAC descriptors ---------------------------------------------------------------------

/// One 32-bit internal-DMA descriptor (chained mode), as the controller reads it from memory.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdmacDesc {
    pub des0: u32,
    pub des1: u32,
    pub des2: u32,
    pub des3: u32,
}

pub const IDMAC_OWN: u32 = 1 << 31;
pub const IDMAC_CH: u32 = 1 << 4;
pub const IDMAC_FS: u32 = 1 << 3;
pub const IDMAC_LD: u32 = 1 << 2;
pub const IDMAC_DIC: u32 = 1 << 1;
/// Bytes one descriptor moves (a page: buffers stay page-granular for non-coherent DMA).
pub const IDMAC_MAX_BYTES: usize = 4096;

/// Fills `out` with the chain that moves `len` bytes at bus address `buf_bus`; the descriptors
/// themselves live at bus address `desc_bus`. Returns how many it used.
pub fn idmac_chain(buf_bus: u32, len: usize, desc_bus: u32, out: &mut [IdmacDesc]) -> SocResult<usize> {
    let n = len.div_ceil(IDMAC_MAX_BYTES);
    if len == 0 || n > out.len() || u64::from(buf_bus) + len as u64 > 1 << 32 {
        return Err(SocError::InvalidArg);
    }
    for (i, d) in out[..n].iter_mut().enumerate() {
        let bytes = (len - i * IDMAC_MAX_BYTES).min(IDMAC_MAX_BYTES);
        let mut flags = IDMAC_OWN | IDMAC_CH | IDMAC_DIC;
        if i == 0 {
            flags |= IDMAC_FS;
        }
        if i == n - 1 {
            flags |= IDMAC_LD;
            flags &= !IDMAC_DIC;
        }
        let next = desc_bus + ((i + 1) % n * core::mem::size_of::<IdmacDesc>()) as u32;
        *d = IdmacDesc { des0: flags, des1: bytes as u32, des2: buf_bus + (i * IDMAC_MAX_BYTES) as u32, des3: if i == n - 1 { 0 } else { next } };
    }
    Ok(n)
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mmio::{MockDevice, MockMmio, MockRegs};
    use makepad_os_core::store::{workspace_len, Store};
    use std::collections::{BTreeMap, VecDeque};

    const B: u64 = SDMMC_BASE;

    /// An SDHC card (sparse contents) behind a DW-MMC FIFO of `FIFO_WORDS` words.
    pub(crate) struct Card {
        pub(crate) sectors: BTreeMap<u64, [u8; 512]>,
        total_sectors: u64,
        high_capacity: bool,
        v2: bool,
        acmd41_polls_left: u32,
        app: bool,
        rca: u16,
        four_bit: bool,
        log: Vec<u8>,
        fifo: VecDeque<u32>,
        pending_read: VecDeque<u32>,
        write: Option<(u64, usize, Vec<u8>)>,
        pub(crate) torn_writes_left: usize,
        pub(crate) written_runs: Vec<(u64, usize)>,
        fail_next_read_crc: bool,
    }

    impl Card {
        pub(crate) fn new(total_sectors: u64) -> Self {
            Self {
                sectors: BTreeMap::new(),
                total_sectors,
                high_capacity: true,
                v2: true,
                acmd41_polls_left: 3,
                app: false,
                rca: 0xB368,
                four_bit: false,
                log: Vec::new(),
                fifo: VecDeque::new(),
                pending_read: VecDeque::new(),
                write: None,
                torn_writes_left: 0,
                written_runs: Vec::new(),
                fail_next_read_crc: false,
            }
        }
        pub(crate) fn sector(&self, lba: u64) -> [u8; 512] {
            self.sectors.get(&lba).copied().unwrap_or([0; 512])
        }
        pub(crate) fn write_bytes(&mut self, lba: u64, data: &[u8]) {
            for (i, chunk) in data.chunks(SECTOR).enumerate() {
                self.sectors.entry(lba + i as u64).or_insert([0; SECTOR])[..chunk.len()].copy_from_slice(chunk);
            }
        }
        fn refill(&mut self) {
            while self.fifo.len() < FIFO_WORDS as usize {
                match self.pending_read.pop_front() {
                    Some(w) => self.fifo.push_back(w),
                    None => break,
                }
            }
        }
        fn command(&mut self, regs: &mut MockRegs, cmd: u32) {
            let index = (cmd & 0x3F) as u8;
            let arg = regs.get(B + CMDARG);
            let app = core::mem::take(&mut self.app);
            self.log.push(index);
            let mut resp = [0u32; 4];
            let mut st = INT_CMD_DONE;
            let lba = |a: u32| if self.high_capacity { u64::from(a) } else { u64::from(a) / 512 };
            match (app, index) {
                (_, 0) => {}
                (false, 8) if self.v2 => resp[0] = arg & 0xFFF,
                (false, 8) => st = INT_RTO,
                (_, 55) => {
                    self.app = true;
                    resp[0] = 1 << 5;
                }
                (true, 41) => {
                    if self.acmd41_polls_left > 0 {
                        self.acmd41_polls_left -= 1;
                        resp[0] = 0x00FF_8000;
                    } else {
                        resp[0] = 0x00FF_8000 | (1 << 31) | if self.high_capacity && arg & (1 << 30) != 0 { 1 << 30 } else { 0 };
                    }
                }
                (_, 2) => resp = [0x1122_3344, 0x5566_7788, 0x99AA_BBCC, 0x0353_4453],
                (_, 3) => resp[0] = u32::from(self.rca) << 16,
                (_, 9) => {
                    assert_eq!(arg >> 16, u32::from(self.rca), "CMD9 to the card's RCA");
                    let c_size = (self.total_sectors / 1024 - 1) as u128;
                    let csd: u128 = (1u128 << 126) | (c_size << 48) | 1;
                    resp = [csd as u32, (csd >> 32) as u32, (csd >> 64) as u32, (csd >> 96) as u32];
                }
                (_, 7) | (_, 16) | (_, 12) => {}
                (true, 6) => self.four_bit = arg & 3 == 2,
                (_, 17) | (_, 18) => {
                    let count = regs.get(B + BYTCNT) as u64 / 512;
                    for s in 0..count {
                        let data = self.sector(lba(arg) + s);
                        for w in data.chunks(4) {
                            self.pending_read.push_back(u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
                        }
                    }
                    if core::mem::take(&mut self.fail_next_read_crc) {
                        self.pending_read.clear();
                        st |= INT_DCRC;
                    }
                    self.refill();
                }
                (_, 24) | (_, 25) => self.write = Some((lba(arg), regs.get(B + BYTCNT) as usize, Vec::new())),
                _ => st = INT_RTO,
            }
            for (i, r) in resp.iter().enumerate() {
                regs.set(B + RESP0 + i as u64 * 4, *r);
            }
            regs.set(B + RINTSTS, regs.get(B + RINTSTS) | st);
        }
    }

    impl MockDevice for Card {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr - B {
                STATUS => Some((self.fifo.len() as u32) << 17 | if self.fifo.is_empty() { STATUS_FIFO_EMPTY } else { 0 }),
                CDETECT => Some(0),
                DATA => {
                    let w = self.fifo.pop_front().unwrap_or(0xDEAD_DEAD);
                    self.refill();
                    if self.fifo.is_empty() && self.pending_read.is_empty() {
                        regs.set(B + RINTSTS, regs.get(B + RINTSTS) | INT_DTO);
                    }
                    Some(w)
                }
                RINTSTS => {
                    let mut v = regs.get(B + RINTSTS);
                    if !self.fifo.is_empty() {
                        v |= INT_RXDR;
                    }
                    if self.write.as_ref().is_some_and(|w| w.2.len() < w.1) {
                        v |= INT_TXDR;
                    }
                    Some(v)
                }
                _ => None,
            }
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            match addr - B {
                CMD if v & CMD_START != 0 => {
                    regs.set(addr, v & !CMD_START);
                    if v & CMD_UPDATE_CLOCK_ONLY == 0 {
                        self.command(regs, v);
                    }
                    true
                }
                CTRL => {
                    if v & CTRL_FIFO_RESET != 0 {
                        self.fifo.clear();
                        self.pending_read.clear();
                    }
                    regs.set(addr, v & !CTRL_ALL_RESETS);
                    true
                }
                RINTSTS => {
                    regs.set(addr, regs.get(addr) & !v);
                    true
                }
                DATA => {
                    let (lba, total, buf) = self.write.as_mut().expect("DATA written outside a write command");
                    buf.extend_from_slice(&v.to_le_bytes());
                    if buf.len() >= *total {
                        let (lba, mut buf) = (*lba, core::mem::take(buf));
                        self.written_runs.push((lba, buf.len() / SECTOR));
                        if self.torn_writes_left > 0 {
                            self.torn_writes_left -= 1;
                            *buf.last_mut().unwrap() ^= 1;
                        }
                        for (i, s) in buf.chunks(512).enumerate() {
                            self.sectors.insert(lba + i as u64, s.try_into().unwrap());
                        }
                        self.write = None;
                        regs.set(B + RINTSTS, regs.get(B + RINTSTS) | INT_DTO);
                    }
                    true
                }
                _ => false,
            }
        }
    }

    pub(crate) fn stock_card() -> MockMmio<Card> {
        let mut card = Card::new(32 * 1024 * 1024);
        let text = concat!(
            "FIRMWARE_VER: 7.1.2\r\nMACHINE_MODEL:rk3399_rigol\r\nMACHINE_ID: 007\r\nMANUFACTURER: RK3399\r\n",
            "MAGIC: 0x5041524B\r\nCHECK_MASK: 0x80\r\nPWR_HLD: 0,0,A,0,1\r\n",
            "#KERNEL_IMG: 0x00280000\r\n#FDT_NAME: rk-kernel.dtb\r\n#RECOVER_KEY: 1,1,0,20,0\r\n",
            "#in section, per section 512(0x200) bytes\r\n",
            "CMDLINE: androidboot.baseband=N/A androidboot.selinux=disabled androidboot.hardware=rk30board ",
            "androidboot.console=ttyFIQ0 init=/init mtdparts=rk29xxnand:",
            "0x00002000@0x00000000(parameter),0x00002000@0x00002000(uboot),0x00002000@0x00004000(trust),",
            "0x00002000@0x00006000(misc),0x00008000@0x00008000(resource),0x0000C000@0x00010000(kernel),",
            "0x00010000@0x0001C000(boot),0x00020000@0x0002C000(recovery),0x00038000@0x0004C000(backup),",
            "0x00040000@0x00084000(cache),0x00400000@0x000C4000(system),0x00008000@0x004C4000(metadata),",
            "0x00000040@0x004CC000(verity_mode),0x00002000@0x004CC040(baseparamer),0x00000400@0x004CE040(frp),",
            "0x000FA000@0x004CE440(rigol),-@0x00600000(userdata)\r\n"
        );
        assert_eq!(text.len(), 930);
        let mut parm = Vec::from(*b"PARM");
        parm.extend_from_slice(&930u32.to_le_bytes());
        parm.extend_from_slice(text.as_bytes());
        card.write_bytes(dho900_card::PARM_LBA, &parm);
        MockMmio::with_device(card)
    }

    pub(crate) fn stock_host(m: &MockMmio<Card>) -> DwMmc<&MockMmio<Card>> {
        let mut host = DwMmc::new(m, B, 50_000_000);
        host.init_card(25_000_000).unwrap();
        host
    }

    #[test]
    fn parm_table_reads_real_930_byte_dho924s_layout() {
        let m = stock_card();
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        table.verify_dho900().unwrap();
        assert_eq!(table.parts.len(), 17);
        for (name, lba) in [
            ("parameter", 8_192), ("uboot", 16_384), ("trust", 24_576), ("misc", 32_768),
            ("resource", 40_960), ("kernel", 73_728), ("boot", 122_880), ("recovery", 188_416),
            ("backup", 319_488), ("cache", 548_864), ("system", 811_008), ("metadata", 5_005_312),
            ("verity_mode", 5_038_080), ("baseparamer", 5_038_144), ("frp", 5_046_336),
            ("rigol", 5_047_360), ("userdata", 6_299_648),
        ] {
            assert_eq!(table.find(name).unwrap().lba, lba, "{name}");
        }
        let mut first = [0; SECTOR];
        host.read_sectors(dho900_card::PARM_LBA, &mut first).unwrap();
        assert_eq!(ParmTable::parse(&first, dho900_card::PARM_LBA), Err(SocError::Corrupt));
    }

    fn parm_block(text: &str) -> [u8; 512] {
        let mut b = [0u8; 512];
        b[..4].copy_from_slice(b"PARM");
        b[4..8].copy_from_slice(&(text.len() as u32).to_le_bytes());
        b[8..8 + text.len()].copy_from_slice(text.as_bytes());
        b
    }

    const PARM_TEXT: &str = "FIRMWARE_VER:6.0.1\nMACHINE_MODEL:DHO900\nCMDLINE: console=ttyFIQ0 mtdparts=rk29xxnand:0x00002000@0x00002000(uboot),0x00002000@0x00004000(trust),0x00002000@0x00006000(misc),0x00008000@0x00014000(resource),0x00008000@0x0000c000(kernel),0x00010000@0x0001c000(boot),0x00020000@0x0002c000(recovery),0x00040000@0x0006c000(makepad),0x00100000@0x004ce440(rigol),-@0x005ce440(userdata:grow)\n";

    #[test]
    fn dwmmc_helpers_cmd_flags_clock_csd_and_idmac() {
        assert_eq!(clk_div(50_000_000, 400_000), Ok(63), "50 MHz / 126 = 397 kHz");
        assert_eq!(clk_div(50_000_000, 25_000_000), Ok(1));
        assert_eq!(clk_div(50_000_000, 50_000_000), Ok(0), "bypass");
        assert!(clk_div(400_000_000, 100_000).is_err(), "divider is 8 bits");

        let read_multi = cmd_flags(18, Resp::R1, Some(true), true);
        assert_eq!(read_multi & 0x3F, 18);
        assert!(read_multi & CMD_DATA_EXPECTED != 0 && read_multi & CMD_WRITE == 0 && read_multi & CMD_SEND_AUTO_STOP != 0, "multi read with auto-stop");
        let write = cmd_flags(24, Resp::R1, Some(false), false);
        assert!(write & CMD_WRITE != 0 && write & CMD_SEND_AUTO_STOP == 0, "single write");
        assert_eq!(cmd_flags(41, Resp::R3, None, false) & CMD_CHECK_CRC, 0, "R3 has no CRC");
        assert!(cmd_flags(9, Resp::R2, None, false) & CMD_LONG_RESP != 0, "R2 is long");
        assert!(cmd_flags(0, Resp::None, None, false) & CMD_SEND_INIT != 0, "CMD0 sends the init clocks");
        assert!(cmd_flags(12, Resp::R1b, None, false) & CMD_STOP_ABORT != 0, "CMD12 aborts");

        let c_size: u128 = 15_159; // a 7.4 GiB SDHC card
        assert_eq!(csd_sectors((1 << 126) | (c_size << 48)), Ok((15_159 + 1) * 1024), "CSD v2");
        // CSD v1: 2 GiB = (4095 + 1) * 2^(7 + 2) * 2^10.
        let v1: u128 = (4095u128 << 62) | (7u128 << 47) | (10u128 << 80);
        assert_eq!(csd_sectors(v1), Ok(2 * 1024 * 1024 * 1024 / 512), "CSD v1");
        assert_eq!(csd_sectors(3 << 126), Err(SocError::Corrupt), "reserved CSD structure");

        let mut descs = [IdmacDesc::default(); 4];
        assert_eq!(idmac_chain(0x1000_0000, 10_000, 0x2000_0000, &mut descs), Ok(3));
        assert_eq!(descs[0].des0 & (IDMAC_OWN | IDMAC_FS | IDMAC_CH), IDMAC_OWN | IDMAC_FS | IDMAC_CH, "first: owned, first segment");
        assert_eq!(descs[2].des0 & (IDMAC_LD | IDMAC_DIC), IDMAC_LD, "last: last descriptor, interrupts on");
        assert_eq!([descs[0].des1, descs[1].des1, descs[2].des1], [4096, 4096, 10_000 - 8192], "sizes");
        assert_eq!([descs[0].des2, descs[1].des2, descs[2].des2], [0x1000_0000, 0x1000_1000, 0x1000_2000], "buffers");
        assert_eq!([descs[0].des3, descs[1].des3], [0x2000_0010, 0x2000_0020], "chained to the next descriptor");
        assert_eq!(idmac_chain(0x1000_0000, 20_000, 0x2000_0000, &mut descs), Err(SocError::InvalidArg), "too few descriptors");
        assert_eq!(idmac_chain(0xFFFF_F000, 8192, 0, &mut descs), Err(SocError::InvalidArg), "buffer crosses 4 GiB");
    }

    #[test]
    fn parm_table_parses_and_verifies_dho900_layout() {
        let t = ParmTable::parse(&parm_block(PARM_TEXT), dho900_card::PARM_LBA).unwrap();
        assert_eq!(t.parts.len(), 10, "every partition");
        assert_eq!(t.find("boot"), Some(&ParmPartition { name: "boot".into(), lba: 122_880, sectors: Some(0x1_0000) }));
        assert_eq!(t.find("recovery").unwrap().lba, 188_416);
        assert_eq!(t.find("misc").unwrap().lba, 32_768);
        assert_eq!(t.find("rigol").unwrap().lba, 5_047_360);
        assert_eq!(t.find("userdata"), Some(&ParmPartition { name: "userdata".into(), lba: 0x5ce440 + 8192, sectors: None }), ":grow stripped");
        assert_eq!(t.verify_dho900(), Ok(()), "stock layout");

        let moved = PARM_TEXT.replace("0x00020000@0x0002c000(recovery)", "0x00020000@0x0002e000(recovery)");
        let t2 = ParmTable::parse(&parm_block(&moved), dho900_card::PARM_LBA);
        assert!(t2.is_err() || t2.unwrap().verify_dho900().is_err(), "a moved recovery is not the stock card");
        let shrunk = PARM_TEXT.replace("0x00010000@0x0001c000(boot)", "0x00008000@0x0001c000(boot)");
        assert_eq!(ParmTable::parse(&parm_block(&shrunk), 8192).unwrap().verify_dho900(), Err(SocError::Corrupt), "a resized boot");
        let overlap = PARM_TEXT.replace("0x00040000@0x0006c000(makepad)", "0x00040000@0x0002c000(makepad)");
        assert_eq!(ParmTable::parse(&parm_block(&overlap), 8192), Err(SocError::Corrupt), "overlapping partitions");
        let mut bad = parm_block(PARM_TEXT);
        bad[0] = b'X';
        assert_eq!(ParmTable::parse(&bad, 8192), Err(SocError::Corrupt), "bad magic");
        assert_eq!(ParmTable::parse(&parm_block("CMDLINE: console=ttyS2"), 8192), Err(SocError::Corrupt), "no mtdparts");
    }

    #[test]
    fn dwmmc_brings_up_sdhc_reads_writes_and_hosts_a_store() {
        let total = 16 * 1024 * 1024 * 2; // a 16 GiB card, stored sparsely
        let mut card = Card::new(total);
        card.sectors.insert(dho900_card::PARM_LBA, parm_block(PARM_TEXT));
        let m = MockMmio::with_device(card);
        let mut host = DwMmc::new(&m, SDMMC_BASE, 50_000_000);
        let info = host.init_card(25_000_000).unwrap();
        assert_eq!(info, CardInfo { rca: 0xB368, high_capacity: true, v2: true, sectors: total, cid: info.cid }, "card info");
        assert_eq!(&m.dev.borrow().log[..6], &[0, 8, 55, 41, 55, 41], "CMD0, CMD8, then ACMD41 polled");
        assert!(m.dev.borrow().log.ends_with(&[2, 3, 9, 7, 55, 6]), "CID, RCA, CSD, select, 4-bit bus");
        assert!(m.dev.borrow().four_bit, "card switched to 4 bits");
        assert_eq!(m.get(B + CTYPE), 1, "host switched to 4 bits");
        assert_eq!(m.get(B + CLKDIV), 1, "25 MHz transfer clock");
        assert_eq!(m.get(B + CLKENA), 1);

        // Single and multi-sector reads, across the FIFO size.
        let mut one = [0u8; 512];
        host.read_sectors(dho900_card::PARM_LBA, &mut one).unwrap();
        assert_eq!(&one[..4], b"PARM", "CMD17 read the PARM block");
        let table = ParmTable::parse(&one, dho900_card::PARM_LBA).unwrap();
        table.verify_dho900().unwrap();

        let pattern: Vec<u8> = (0..8 * 512).map(|i| (i * 31 % 251) as u8).collect();
        host.write_sectors(1_000, &pattern).unwrap();
        let mut back = std::vec![0u8; 8 * 512];
        host.read_sectors(1_000, &mut back).unwrap();
        assert_eq!(back, pattern, "CMD25 then CMD18 round trip");
        assert!(m.dev.borrow().log.contains(&25) && m.dev.borrow().log.contains(&18), "multi-block commands used");
        assert_eq!(host.read_sectors(total - 1, &mut back), Err(SocError::InvalidArg), "read past the end refused");
        assert_eq!(host.read_sectors(0, &mut [0u8; 100]), Err(SocError::InvalidArg), "partial sector refused");

        m.dev.borrow_mut().fail_next_read_crc = true;
        assert_eq!(host.read_sectors(1_000, &mut one), Err(SocError::Crc), "data CRC error reported");
        host.read_sectors(1_000, &mut one).unwrap();
        assert_eq!(&one[..], &pattern[..512], "the host recovers after an error");

        // The boot partition is read-only, whatever is asked.
        let boot = SdBlockDevice::open(DwMmc { mmio: &m, base: SDMMC_BASE, ciu_hz: 50_000_000, card: host.card }, &table, "boot", true).unwrap();
        assert!(!boot.is_writable(), "boot never writable");
        let mut boot = boot;
        assert_eq!(boot.write_blocks(0, &[0u8; 4096]), Err(HalError::Unsupported), "write to boot refused");
        assert_eq!(boot.block_count(), 0x1_0000 / 8);

        // The makepad partition hosts a store: format, put, commit, remount, get.
        let dev = SdBlockDevice::open(host, &table, "makepad", true).unwrap();
        assert!(dev.is_writable());
        let blocks = dev.block_count();
        assert_eq!(blocks, 0x4_0000 / 8, "128 MiB partition in 4 KiB blocks");
        let mut ws = std::vec![0u8; workspace_len(blocks)];
        let mut store = Store::format(dev, &mut ws).unwrap();
        store.put_kv(b"drivers/rk3399_soc", b"loaded").unwrap();
        let dev = store.into_device();
        let mut ws2 = std::vec![0u8; workspace_len(blocks)];
        let mut store = Store::mount(dev, &mut ws2).unwrap();
        let mut out = [0u8; 16];
        let n = store.get_kv(b"drivers/rk3399_soc", &mut out).unwrap();
        assert_eq!(&out[..n], b"loaded", "the store round-trips through the SD host");
        let first = 0x6c000 + 8192;
        assert!(m.dev.borrow().sectors.keys().any(|&s| s >= first), "store data landed in the makepad partition");
        assert!(m.dev.borrow().sectors.keys().all(|&s| s == dho900_card::PARM_LBA || s == 1_000 || (1_000..1_008).contains(&s) || s >= first), "nothing else on the card was written");
    }

    #[test]
    fn sd_block_device_writable_bounds_check() {
        // DHO900 layout with explicit `uboot`, `boot`, `recovery`, `system`, `makepad`, `rigol`, `userdata`.
        const FULL_PARM: &str = "FIRMWARE_VER:6.0.1\nMACHINE_MODEL:DHO900\nCMDLINE: console=ttyFIQ0 mtdparts=rk29xxnand:0x00002000@0x00002000(uboot),0x00002000@0x00004000(trust),0x00002000@0x00006000(misc),0x00008000@0x0000c000(kernel),0x00008000@0x00014000(resource),0x00010000@0x0001c000(boot),0x00020000@0x0002c000(recovery),0x00020000@0x0004c000(system),0x00040000@0x0006c000(makepad),0x00100000@0x004ce440(rigol),-@0x005ce440(userdata:grow)\n";
        let total = 16 * 1024 * 1024 * 2; // 16 GiB card
        let mut card = Card::new(total);
        card.sectors.insert(dho900_card::PARM_LBA, parm_block(FULL_PARM));
        let m = MockMmio::with_device(card);
        let mut host = DwMmc::new(&m, SDMMC_BASE, 50_000_000);
        host.init_card(25_000_000).unwrap();

        let mut parm = [0u8; 512];
        host.read_sectors(dho900_card::PARM_LBA, &mut parm).unwrap();
        let table = ParmTable::parse(&parm, dho900_card::PARM_LBA).unwrap();
        table.verify_dho900().unwrap();

        // 1. Every stock partition MUST reject writes even when `allow_write = true`.
        let block = [0xA5u8; STORE_BLOCK_SIZE];
        for stock in ["uboot", "trust", "misc", "kernel", "resource", "boot", "recovery", "system", "rigol", "userdata"] {
            let h = DwMmc { mmio: &m, base: SDMMC_BASE, ciu_hz: 50_000_000, card: host.card };
            let mut dev = SdBlockDevice::open(h, &table, stock, true).expect(stock);
            assert!(!dev.is_writable(), "stock partition `{stock}` must never be writable");
            assert_eq!(dev.write_blocks(0, &block), Err(HalError::Unsupported), "write to `{stock}` block 0 must fail");
            let last = dev.block_count() - 1;
            assert_eq!(dev.write_blocks(last, &block), Err(HalError::Unsupported), "write to `{stock}` last block must fail");
        }

        // Even a synthetic partition named `PARM` must never be writable.
        let mut parm_table = table.clone();
        parm_table.parts.push(ParmPartition { name: String::from("PARM"), lba: dho900_card::PARM_LBA, sectors: Some(8) });
        let mut parm_dev = SdBlockDevice::open(
            DwMmc { mmio: &m, base: SDMMC_BASE, ciu_hz: 50_000_000, card: host.card },
            &parm_table,
            "PARM",
            true,
        )
        .unwrap();
        assert!(!parm_dev.is_writable(), "PARM must never be writable");
        assert_eq!(parm_dev.write_blocks(0, &block), Err(HalError::Unsupported));

        // 2. `makepad` opened with `allow_write = false` rejects writes.
        let mut ro_dev = SdBlockDevice::open(
            DwMmc { mmio: &m, base: SDMMC_BASE, ciu_hz: 50_000_000, card: host.card },
            &table,
            dho900_card::MAKEPAD_PARTITION,
            false,
        )
        .unwrap();
        assert!(!ro_dev.is_writable());
        assert_eq!(ro_dev.write_blocks(0, &block), Err(HalError::Unsupported));

        // 3. `makepad` opened with `allow_write = true` allows writes strictly inside its LBA range
        //    and hard-rejects every out-of-bounds / overflow / unaligned write.
        let mut rw_dev = SdBlockDevice::open(host, &table, dho900_card::MAKEPAD_PARTITION, true).unwrap();
        assert!(rw_dev.is_writable());
        let (lba_start, lba_end) = rw_dev.lba_range();
        let blocks = rw_dev.block_count();
        assert_eq!(lba_start, 0x0006_c000 + dho900_card::PARM_LBA);
        assert_eq!(lba_end - lba_start, 0x0004_0000);
        assert_eq!(blocks, 0x0004_0000 / 8);

        // First block and last block succeed and round-trip.
        let first_pat = [0x11u8; STORE_BLOCK_SIZE];
        let last_pat = [0x22u8; STORE_BLOCK_SIZE];
        assert_eq!(rw_dev.write_blocks(0, &first_pat), Ok(()));
        assert_eq!(rw_dev.write_blocks(blocks - 1, &last_pat), Ok(()));
        let mut rd = [0u8; STORE_BLOCK_SIZE];
        rw_dev.read_blocks(0, &mut rd).unwrap();
        assert_eq!(rd, first_pat);
        rw_dev.read_blocks(blocks - 1, &mut rd).unwrap();
        assert_eq!(rd, last_pat);

        // Out-of-bounds, straddling, overflow, and unaligned writes are hard-rejected.
        assert_eq!(rw_dev.write_blocks(blocks, &block), Err(HalError::InvalidArg));
        assert_eq!(rw_dev.write_blocks(blocks + 100, &block), Err(HalError::InvalidArg));
        assert_eq!(rw_dev.write_blocks(u64::MAX, &block), Err(HalError::InvalidArg));
        let two_blocks = [0x33u8; STORE_BLOCK_SIZE * 2];
        assert_eq!(rw_dev.write_blocks(blocks - 1, &two_blocks), Err(HalError::InvalidArg));
        assert_eq!(rw_dev.write_blocks(0, &[0u8; 512]), Err(HalError::InvalidArg));

        // Verify strictly ZERO sectors outside `[lba_start..lba_end)` (other than the initial PARM block) were touched.
        let written_sectors: Vec<u64> = m.dev.borrow().sectors.keys().copied().collect();
        for s in written_sectors {
            assert!(
                s == dho900_card::PARM_LBA || (s >= lba_start && s < lba_end),
                "unexpected write to sector {s} outside makepad range {lba_start}..{lba_end}"
            );
        }
    }
}

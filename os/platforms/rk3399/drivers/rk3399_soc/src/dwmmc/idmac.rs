use super::*;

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

/// A leased 32-bit bus window. Descriptors are non-cacheable. The implementation
/// owns the cache maintenance and barriers for the separate data buffer.
pub trait IdmacMemory {
    fn desc_bus(&self) -> u32;
    fn desc_capacity(&self) -> usize;
    /// Publish des1..des3 before handing ownership to the device in des0.
    fn write_desc(&mut self, index: usize, d: IdmacDesc);
    fn read_desc0(&self, index: usize) -> u32;
    fn buf_bus(&self) -> u32;
    fn buf_len(&self) -> usize;
    fn fill(&mut self, byte: u8);
    fn begin_device_write(&mut self, len: usize);
    fn finish_device_write(&mut self, out: &mut [u8]);
    /// Copies `data` to the start of the buffer and makes it visible to the device.
    fn begin_device_read(&mut self, data: &[u8]);
    fn retire(&mut self);
}

pub const PLDMND: u64 = 0x84;
pub const BMOD_SWR: u32 = 1 << 0;
pub const BMOD_FB: u32 = 1 << 1;
pub const BMOD_DE: u32 = 1 << 7;
pub const IDSTS_TI: u32 = 1 << 0;
pub const IDSTS_RI: u32 = 1 << 1;
pub const IDSTS_FBE: u32 = 1 << 2;
pub const IDSTS_DU: u32 = 1 << 4;
pub const IDSTS_CES: u32 = 1 << 5;
pub const IDSTS_CLEAR: u32 = 0x337;
pub const IDINTEN_ALL: u32 = IDSTS_CLEAR;
pub const IDMAC_ER: u32 = 1 << 5;
pub const IDMAC_CES: u32 = 1 << 30;
const DMA_POLL_US: u64 = 5;
const OWN_SETTLE_US: u64 = 100;
pub const DMA_MIN_BYTES: usize = MAX_SECTORS_PER_CMD * SECTOR;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FaultClass { Bus, Engine }

pub(super) struct DmaFail {
    pub(super) err: SocError,
    pub(super) class: FaultClass,
}

impl DmaFail {
    fn bus(err: SocError) -> Self { Self { err, class: FaultClass::Bus } }
    fn engine(err: SocError) -> Self { Self { err, class: FaultClass::Engine } }
}

/// Build descriptor i of a validated n-descriptor transfer.
pub fn idmac_desc(i: usize, n: usize, len: usize, buf_bus: u32, desc_bus: u32) -> IdmacDesc {
    let last = i + 1 == n;
    let offset = i * IDMAC_MAX_BYTES;
    let flags = if last { IDMAC_LD } else { IDMAC_CH | IDMAC_DIC };
    IdmacDesc {
        des0: IDMAC_OWN | flags | if i == 0 { IDMAC_FS } else { 0 },
        des1: (len - offset).min(IDMAC_MAX_BYTES) as u32,
        des2: buf_bus + offset as u32,
        des3: if last { 0 } else { desc_bus + ((i + 1) * size_of::<IdmacDesc>()) as u32 },
    }
}

fn fits_window(base: u32, count: usize, stride: usize) -> bool {
    count as u64 <= ((1u64 << 32) - u64::from(base)) / stride as u64
}

pub fn idmac_chain(buf_bus: u32, len: usize, desc_bus: u32, out: &mut [IdmacDesc]) -> SocResult<usize> {
    let n = len.div_ceil(IDMAC_MAX_BYTES);
    if len == 0 || n > out.len() || !fits_window(buf_bus, len, 1) || !fits_window(desc_bus, n, size_of::<IdmacDesc>()) {
        return Err(SocError::InvalidArg);
    }
    for (i, d) in out[..n].iter_mut().enumerate() {
        *d = idmac_desc(i, n, len, buf_bus, desc_bus);
    }
    Ok(n)
}

/// The caller's side of one transfer.
enum Xfer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl<M: MmioSpace> DwMmc<M> {
    pub fn attach_dma(&mut self, mut mem: Box<dyn IdmacMemory + Send>) -> SocResult<()> {
        let hcon = self.r(HCON);
        if (hcon >> 16) & 3 != 0 || (hcon >> 27) & 1 != 0 || (hcon >> 7) & 7 != 1
            || mem.buf_len() < DMA_MIN_BYTES || mem.buf_len() % 4096 != 0 || mem.buf_bus() % 4096 != 0
            || mem.desc_bus() % 16 != 0 || mem.desc_capacity() < DMA_MIN_BYTES / IDMAC_MAX_BYTES
            || !fits_window(mem.buf_bus(), mem.buf_len(), 1)
            || !fits_window(mem.desc_bus(), mem.desc_capacity(), size_of::<IdmacDesc>())
        {
            mem.retire();
            return Err(SocError::InvalidArg);
        }
        self.dma = Some(mem);
        Ok(())
    }

    pub fn detach_dma(&mut self) -> Option<Box<dyn IdmacMemory + Send>> { self.dma.take() }

    pub fn retire_dma(&mut self) {
        if let Some(mut m) = self.detach_dma() {
            m.retire();
            self.stats.dma_retired += 1;
        }
    }

    pub fn dma_attached(&self) -> bool { self.dma.is_some() }

    pub fn dma_fill(&mut self, byte: u8) {
        if let Some(m) = self.dma.as_mut() { m.fill(byte); }
    }

    fn idmac_stop(&self) {
        self.w(BMOD, 0);
        self.w(CTRL, self.r(CTRL) & !(CTRL_USE_IDMAC | CTRL_DMA_ENABLE));
        self.w(IDSTS, IDSTS_CLEAR);
        self.w(IDINTEN, 0);
    }

    pub(super) fn idmac_abort(&self) -> SocResult<()> {
        self.w(IDINTEN, 0);
        self.w(BMOD, 0);
        self.w(BMOD, BMOD_SWR);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(BMOD) & BMOD_SWR == 0)?;
        let resets = CTRL_DMA_RESET | CTRL_FIFO_RESET;
        self.w(CTRL, (self.r(CTRL) & !(CTRL_USE_IDMAC | CTRL_DMA_ENABLE)) | resets);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(CTRL) & resets == 0 && self.idmac_idle())?;
        self.w(IDSTS, IDSTS_CLEAR);
        Ok(())
    }

    pub(super) fn idmac_idle(&self) -> bool { (self.r(IDSTS) >> 13) & 0xF == 0 }

    pub(super) fn reset_controller(&mut self) -> SocResult<()> {
        self.controller_poisoned = true;
        self.w(IDINTEN, 0);
        self.w(BMOD, 0);
        self.w(CTRL, CTRL_ALL_RESETS);
        self.w(BMOD, BMOD_SWR);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || {
            self.r(CTRL) & CTRL_ALL_RESETS == 0 && self.r(BMOD) & BMOD_SWR == 0 && self.idmac_idle()
        })?;
        self.w(IDSTS, IDSTS_CLEAR);
        self.w(RINTSTS, u32::MAX);
        self.update_clock()?;
        self.controller_poisoned = false;
        Ok(())
    }

    pub(super) fn read_chunk_dma(&mut self, cmd: u8, lba: u64, buf: &mut [u8], off: &mut usize) -> Result<(), DmaFail> {
        let mut mem = self.dma.take().expect("DMA read requires a lease");
        let len = buf.len();
        let result = self.transfer_dma(&mut *mem, cmd, lba, Xfer::Read(buf));
        self.dma = Some(mem);
        let ri_missing = result?;
        if ri_missing { self.stats.ri_missing += 1; }
        *off = len;
        Ok(())
    }

    /// Writes one chunk and waits until the card has programmed it. The first one is read back
    /// without the engine.
    pub(super) fn write_chunk_dma(&mut self, cmd: u8, lba: u64, buf: &[u8], off: &mut usize) -> Result<(), DmaFail> {
        let mut mem = self.dma.take().expect("DMA write requires a lease");
        let result = self.transfer_dma(&mut *mem, cmd, lba, Xfer::Write(buf));
        self.dma = Some(mem);
        result?;
        *off = buf.len();
        if !self.dma_write_proven {
            self.read_back(lba, buf).map_err(DmaFail::engine)?;
            self.dma_write_proven = true;
        }
        Ok(())
    }

    fn read_back(&self, lba: u64, expected: &[u8]) -> SocResult<()> {
        let mut sector = [0; SECTOR];
        for (i, want) in expected.chunks(SECTOR).enumerate() {
            self.read_chunk(17, lba + i as u64, &mut sector, &mut 0)?;
            if sector != *want { return Err(SocError::Corrupt); }
        }
        Ok(())
    }

    /// True for a read that completed without its receive interrupt.
    fn transfer_dma(&self, mem: &mut dyn IdmacMemory, cmd: u8, lba: u64, xfer: Xfer<'_>) -> Result<bool, DmaFail> {
        let (len, dir, ended, busy_us, stall_us) = match &xfer {
            Xfer::Read(buf) => (buf.len(), Data::Read, IDSTS_RI, DATA_TIMEOUT_US, DATA_STALL_US),
            Xfer::Write(buf) => (buf.len(), Data::Write, IDSTS_TI, WRITE_BUSY_TIMEOUT_US, WRITE_BUSY_TIMEOUT_US),
        };
        self.wait_not_busy(busy_us).map_err(DmaFail::bus)?;
        let resets = CTRL_FIFO_RESET | CTRL_DMA_RESET;
        self.w(CTRL, (self.r(CTRL) & !(CTRL_USE_IDMAC | CTRL_DMA_ENABLE | CTRL_INT_ENABLE)) | resets);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(CTRL) & resets == 0).map_err(DmaFail::engine)?;
        self.w(BMOD, BMOD_SWR);
        poll_until(&self.mmio, CMD_TIMEOUT_US, || self.r(BMOD) & BMOD_SWR == 0).map_err(DmaFail::engine)?;
        self.w(IDSTS, IDSTS_CLEAR);
        self.w(IDINTEN, IDINTEN_ALL);

        let n = len.div_ceil(IDMAC_MAX_BYTES);
        for i in 0..n {
            mem.write_desc(i, idmac_desc(i, n, len, mem.buf_bus(), mem.desc_bus()));
        }
        match &xfer {
            Xfer::Read(_) => mem.begin_device_write(len),
            Xfer::Write(data) => mem.begin_device_read(data),
        }
        self.w(DBADDR, mem.desc_bus());
        self.w(BLKSIZ, SECTOR as u32);
        self.w(BYTCNT, len as u32);
        self.w(CTRL, self.r(CTRL) | CTRL_USE_IDMAC | CTRL_DMA_ENABLE);
        self.w(BMOD, BMOD_DE | BMOD_FB);
        self.w(PLDMND, 1);
        let addr = self.card_addr(lba).map_err(DmaFail::bus)?;
        self.send(cmd, addr, Resp::R1, dir, len > SECTOR).map_err(DmaFail::bus)?;

        let mut last_progress = self.mmio.now_us();
        let mut prev = (0, 0, self.r(TCBCNT));
        let ri_missing = loop {
            let st = self.r(RINTSTS);
            let ids = self.r(IDSTS);
            if st & (INT_DCRC | INT_DRTO | INT_SBE | INT_EBE) != 0 {
                return Err(DmaFail::bus(Self::data_error(st).unwrap_or(SocError::Io)));
            }
            if st & (INT_HTO | INT_FRUN) != 0 || ids & IDSTS_FBE != 0 { return Err(DmaFail::engine(SocError::Io)); }
            if ids & IDSTS_CES != 0 { return Err(DmaFail::bus(SocError::Io)); }
            if st & INT_DTO != 0 {
                if ids & ended != 0 { break false; }
                if self.r(TBBCNT) as usize == len && mem.read_desc0(n - 1) & IDMAC_OWN == 0 {
                    break true;
                }
            }
            let cur = (st, ids, self.r(TCBCNT));
            if cur != prev {
                prev = cur;
                last_progress = self.mmio.now_us();
            }
            if self.mmio.now_us().wrapping_sub(last_progress) > stall_us {
                return Err(DmaFail::engine(SocError::Timeout));
            }
            self.mmio.delay_us(DMA_POLL_US);
        };
        for i in 0..n {
            let start = self.mmio.now_us();
            loop {
                let d0 = mem.read_desc0(i);
                if d0 & IDMAC_OWN == 0 {
                    if d0 & IDMAC_CES != 0 { return Err(DmaFail::bus(SocError::Io)); }
                    break;
                }
                if self.mmio.now_us().wrapping_sub(start) > OWN_SETTLE_US { return Err(DmaFail::engine(SocError::Io)); }
                self.mmio.delay_us(1);
            }
        }
        self.idmac_stop();
        self.w(RINTSTS, INT_DTO | INT_ACD);
        match xfer {
            Xfer::Read(buf) => mem.finish_device_write(buf),
            Xfer::Write(_) => self.wait_not_busy(WRITE_BUSY_TIMEOUT_US).map_err(DmaFail::bus)?,
        }
        Ok(ri_missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwmmc::{
        test_dma::{window, Fault, MockIdmacMem, Ram}, tests::{stock_card, stock_host, Card},
    };
    use crate::mmio::MockMmio;

    fn attached(m: &MockMmio<Card>) -> (DwMmc<&MockMmio<Card>>, Ram) {
        let mut host = stock_host(m);
        let (mem, ram) = window(m);
        host.attach_dma(Box::new(mem)).unwrap();
        (host, ram)
    }

    #[test]
    fn idmac_chain_flags_sizes_and_links() {
        let mut d = [IdmacDesc::default(); 2];
        assert_eq!(idmac_chain(0x2000, 4608, 0x1000, &mut d), Ok(2));
        assert_eq!(d, [
            IdmacDesc { des0: IDMAC_OWN | IDMAC_FS | IDMAC_CH | IDMAC_DIC, des1: 4096, des2: 0x2000, des3: 0x1010 },
            IdmacDesc { des0: IDMAC_OWN | IDMAC_LD, des1: 512, des2: 0x3000, des3: 0 },
        ]);
        assert_eq!(idmac_chain(0xFFFF_FE00, 512, 0xFFFF_FFF0, &mut d), Ok(1));
        assert_eq!(d[0].des0, IDMAC_OWN | IDMAC_FS | IDMAC_LD);
        assert_eq!(d[0].des3, 0);
        for (buf, len, desc) in [(0, 0, 0), (0, 4097, 0xFFFF_FFF0), (1, usize::MAX, 0), (0xFFFF_FE00, 513, 0)] {
            assert_eq!(idmac_chain(buf, len, desc, &mut d), Err(SocError::InvalidArg));
        }
    }

    #[test]
    fn idmac_read_matches_pio_and_leaves_pio_mode() {
        let m = stock_card();
        let mut host = stock_host(&m);
        let mut reference = vec![0; 19 * SECTOR];
        let pattern: Vec<_> = (0..reference.len()).map(|i| (i / 512 + 17 * i) as u8).collect();
        m.dev.borrow_mut().write_bytes(50, &pattern);
        host.read_sectors(50, &mut reference).unwrap();
        let (mem, ram) = window(&m);
        host.attach_dma(Box::new(mem)).unwrap();
        let mut data = vec![0; reference.len()];
        host.read_sectors(50, &mut data).unwrap();
        assert_eq!(reference, pattern);
        assert_eq!(data, reference);
        assert_eq!(m.get(SDMMC_BASE + BMOD), 0);
        assert_eq!(m.get(SDMMC_BASE + CTRL) & (CTRL_USE_IDMAC | CTRL_DMA_ENABLE), 0);
        assert_eq!(m.get(SDMMC_BASE + IDSTS), 0);
        m.clear_writes();
        assert_eq!((host.stats().pio_chunks, host.stats().dma_chunks), (1, 1));
        assert_eq!(ram.lock().unwrap().copies, 1);
    }

    /// Writes go through the engine in 64 KiB chunks; only the first is read back.
    #[test]
    fn idmac_write_matches_pio_and_leaves_pio_mode() {
        let m = stock_card();
        let (mut host, _) = attached(&m);
        let data: Vec<_> = (0..257 * SECTOR).map(|i| (i / SECTOR + 13 * i) as u8).collect();
        m.clear_writes();
        m.dev.borrow_mut().log.clear();
        host.write_sectors(1000, &data).unwrap();
        for (i, sector) in data.chunks(SECTOR).enumerate() {
            assert_eq!(m.dev.borrow().sector(1000 + i as u64), *sector, "sector {i}");
        }
        let log = m.dev.borrow().log.clone();
        assert_eq!((log[0], &log[1..129], &log[129..]), (25, &[17; 128][..], &[25, 24][..]));
        assert_eq!((host.stats().dma_writes, host.stats().faults), (3, 0));
        assert!(m.writes_to(SDMMC_BASE + DATA).is_empty(), "no word through the FIFO by hand");
        assert_eq!(m.get(SDMMC_BASE + BMOD), 0);
        assert_eq!(m.get(SDMMC_BASE + CTRL) & (CTRL_USE_IDMAC | CTRL_DMA_ENABLE), 0);
        assert_eq!((m.get(SDMMC_BASE + IDSTS), m.get(SDMMC_BASE + IDINTEN)), (0, 0));
        let mut back = vec![0; data.len()];
        host.read_sectors(1000, &mut back).unwrap();
        assert_eq!(back, data);
    }

    /// Whatever goes wrong in the engine, the data gets to the card: by hand once it is retired.
    #[test]
    fn idmac_write_faults_end_in_a_good_write() {
        for (fault, retired) in [
            (Fault::Fbe, true), (Fault::Own, true), (Fault::Corrupt, true),
            (Fault::Dcrc, false), (Fault::NoRi, false),
        ] {
            let m = stock_card();
            let (mut host, ram) = attached(&m);
            ram.lock().unwrap().faults.push_back(fault);
            let data: Vec<_> = (0..9 * SECTOR).map(|i| (7 * i + i / SECTOR) as u8).collect();
            host.write_sectors(2000, &data).unwrap();
            for (i, sector) in data.chunks(SECTOR).enumerate() {
                assert_eq!(m.dev.borrow().sector(2000 + i as u64), *sector);
            }
            assert_eq!((ram.lock().unwrap().retired, host.dma_attached()), (retired, !retired));
            assert_eq!(host.stats().dma_writes, u64::from(!retired));
            assert_eq!(host.stats().faults, u64::from(fault != Fault::NoRi));
        }
    }

    #[test]
    fn idmac_start_sequence_order() {
        let m = stock_card();
        let (mut host, _) = attached(&m);
        m.set(SDMMC_BASE + CTRL, CTRL_INT_ENABLE);
        m.clear_writes();
        host.read_sectors(7, &mut [0; SECTOR]).unwrap();
        let writes: Vec<_> = m.writes().into_iter().map(|(r, v)| (r - SDMMC_BASE, v)).collect();
        assert_eq!(writes, [
            (CTRL, CTRL_DMA_RESET | CTRL_FIFO_RESET), (BMOD, BMOD_SWR), (IDSTS, IDSTS_CLEAR), (IDINTEN, IDINTEN_ALL),
            (DBADDR, 0x1000), (BLKSIZ, 512), (BYTCNT, 512), (CTRL, CTRL_USE_IDMAC | CTRL_DMA_ENABLE),
            (BMOD, BMOD_DE | BMOD_FB), (PLDMND, 1), (RINTSTS, u32::MAX), (CMDARG, 7),
            (CMD, cmd_flags(17, Resp::R1, Some(true), false)), (RINTSTS, INT_CMD_DONE),
            (BMOD, 0), (CTRL, 0), (IDSTS, IDSTS_CLEAR), (IDINTEN, 0), (RINTSTS, INT_DTO | INT_ACD),
        ]);
    }

    #[test]
    fn idmac_completes_without_ri_when_descriptors_closed() {
        let m = stock_card();
        let (mut host, ram) = attached(&m);
        let pattern: Vec<_> = (0..19 * SECTOR).map(|i| (i * 29 + i / SECTOR) as u8).collect();
        m.dev.borrow_mut().write_bytes(60, &pattern);
        ram.lock().unwrap().faults.push_back(Fault::NoRi);
        m.clear_writes();
        let mut out = vec![0; pattern.len()];
        host.read_sectors(60, &mut out).unwrap();
        assert_eq!(out, pattern);
        assert_eq!((host.stats().dma_chunks, host.stats().faults, host.stats().ri_missing), (1, 0, 1));
        assert!(host.dma_attached());
        assert_eq!(m.writes_to(SDMMC_BASE + IDINTEN).last(), Some(&0));
        assert_eq!(m.get(SDMMC_BASE + IDSTS), 0);
    }

    fn engine_fallback(fault: Fault) -> TransferDiag {
        let m = stock_card();
        let (mut host, ram) = attached(&m);
        ram.lock().unwrap().faults.push_back(fault);
        let mut data = [0xCD; SECTOR];
        host.read_sectors(dho900_card::PARM_LBA, &mut data).unwrap();
        assert_eq!(&data[..4], b"PARM");
        assert!(!host.dma_attached());
        assert!(ram.lock().unwrap().retired);
        assert_eq!(ram.lock().unwrap().copies, 0);
        assert_eq!((host.stats().dma_retired, host.stats().dma_chunks, host.stats().pio_chunks), (1, 0, 1));
        assert_eq!(host.stats().faults, 1);
        let diag = host.last_error.unwrap();
        assert_eq!((diag.dma, diag.off, diag.card_hz), (true, 0, SD_DS_HZ));
        diag
    }

    #[test]
    fn idmac_fbe_retires_and_pio_completes() {
        assert_ne!(engine_fallback(Fault::Fbe).idsts & IDSTS_FBE, 0);
    }

    #[test]
    fn abort_timeout_requires_confirmed_reset_before_any_more_commands() {
        let b = SDMMC_BASE;
        for (fault, stuck_resets, fail_clock_reload, recovers) in [
            (Fault::Fbe, 1, false, true),
            (Fault::Fbe, 1, true, false),
            (Fault::Fbe, 2, false, false),
            (Fault::FbeStuckFsm, 1, false, false),
        ] {
            let m = stock_card();
            let (mut host, ram) = attached(&m);
            ram.lock().unwrap().faults.push_back(fault);
            m.dev.borrow_mut().stuck_resets_after_fbe = stuck_resets;
            m.dev.borrow_mut().clock_update_error = fail_clock_reload;
            m.clear_writes();
            let mut buf = [0; SECTOR];
            let result = host.read_sectors(dho900_card::PARM_LBA, &mut buf);
            let writes = m.writes();
            let read = writes.iter().position(|&(r, v)| r == b + CMD && v & 63 == 17).unwrap();
            let reset = writes.iter().position(|&w| w == (b + CTRL, CTRL_ALL_RESETS)).unwrap();
            let abort = &writes[read + 1..reset];
            assert!(abort.windows(3).any(|w| w == [(b + IDINTEN, 0), (b + BMOD, 0), (b + BMOD, BMOD_SWR)]));
            assert!(abort.iter().all(|&(r, _)| r != b + CMD), "command before full reset");
            assert_eq!(m.get(b + IDINTEN), 0);
            assert!(ram.lock().unwrap().retired && !host.dma_attached());
            assert_eq!(host.stats().dma_retired, 1);
            let cmd_writes = m.writes_to(b + CMD);
            let cmds: Vec<_> = cmd_writes.iter().filter(|&&v| v & CMD_UPDATE_CLOCK_ONLY == 0).map(|v| v & 63).collect();
            if recovers {
                assert_eq!(result, Ok(()));
                assert!(cmd_writes.iter().any(|&v| v & CMD_UPDATE_CLOCK_ONLY != 0), "clock reload after controller reset");
                assert_eq!(cmds, [17, 12, 17]);
                assert_eq!(&buf[..4], b"PARM");
            } else {
                assert_eq!(result, Err(if fail_clock_reload { SocError::Io } else { SocError::Timeout }));
                assert_eq!(cmds, [17]);
                // Even if the register bits clear later, only a confirmed reset releases this host.
                m.set(b + BMOD, 0);
                m.set(b + IDSTS, 0);
                m.dev.borrow_mut().clock_update_error = false;
                m.clear_writes();
                assert_eq!(host.write_sectors(42, &buf), Err(SocError::Io));
                assert_eq!(host.switch_function(SWITCH_CHECK_HS), Err(SocError::Io));
                assert!(m.writes().is_empty());
                host.init_card(SD_DS_HZ).unwrap();
                host.read_sectors(dho900_card::PARM_LBA, &mut buf).unwrap();
                assert_eq!(&buf[..4], b"PARM");
            }
        }
    }

    #[test]
    fn idmac_dcrc_keeps_dma_then_retires_on_second_fault() {
        let m = stock_card();
        let (mut host, ram) = attached(&m);
        ram.lock().unwrap().faults.push_back(Fault::Dcrc);
        host.set_clock(SD_HS_HZ).unwrap();
        let mut buf = [0; SECTOR];
        host.read_sectors(dho900_card::PARM_LBA, &mut buf).unwrap();
        assert_eq!(&buf[..4], b"PARM");
        assert!(host.dma_attached());
        assert_eq!((host.card_hz(), host.stats().dma_chunks), (SD_DS_HZ, 1));
        assert_eq!(host.last_error.unwrap().card_hz, SD_HS_HZ);

        ram.lock().unwrap().faults.extend([Fault::Dcrc; 2]);
        buf.fill(0xAB);
        host.read_sectors(dho900_card::PARM_LBA, &mut buf).unwrap();
        assert_eq!(&buf[..4], b"PARM");
        assert_ne!(host.last_error.unwrap().rintsts & INT_DCRC, 0);
        assert_eq!((host.stats().dma_retired, host.stats().faults, host.stats().pio_chunks), (1, 3, 1));
        assert!(ram.lock().unwrap().retired);
    }

    #[test]
    fn idmac_owned_descriptor_left_is_engine_fault() {
        let diag = engine_fallback(Fault::Own);
        assert_eq!((diag.rintsts & INT_DTO, diag.idsts & IDSTS_RI), (INT_DTO, IDSTS_RI));
    }

    #[test]
    fn idmac_stall_times_out_and_falls_back() {
        let diag = engine_fallback(Fault::Stall);
        assert_eq!((diag.rintsts & INT_DTO, diag.idsts, diag.tcbcnt), (0, 0, 0));
    }

    #[test]
    fn attach_dma_refuses_bad_hcon_or_window() {
        let m = stock_card();
        let mut host = stock_host(&m);
        let mut refuses = |hcon, mem: MockIdmacMem| {
            m.dev.borrow_mut().hcon = hcon;
            let ram = mem.ram.clone();
            assert_eq!(host.attach_dma(Box::new(mem)), Err(SocError::InvalidArg));
            assert!(ram.lock().unwrap().retired);
            assert!(!host.dma_attached());
        };
        for hcon in [0, 2 << 7, (1 << 7) | (1 << 16), (1 << 7) | (1 << 27)] {
            refuses(hcon, MockIdmacMem::new());
        }
        let good = 1 << 7;
        for len in [DMA_MIN_BYTES - 4096, DMA_MIN_BYTES + 1, usize::MAX & !4095] {
            refuses(good, MockIdmacMem { len, ..MockIdmacMem::new() });
        }
        for buf_bus in [42, 0xFFFF_F000] { refuses(good, MockIdmacMem { buf_bus, ..MockIdmacMem::new() }); }
        for desc_bus in [1, 0xFFFF_FFF0] { refuses(good, MockIdmacMem { desc_bus, ..MockIdmacMem::new() }); }
        for capacity in [127, usize::MAX] { refuses(good, MockIdmacMem { capacity, ..MockIdmacMem::new() }); }
    }
}

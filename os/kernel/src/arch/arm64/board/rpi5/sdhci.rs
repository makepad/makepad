//! BCM2712 eMMC2, 3.3 V SD at high speed (50 MHz) or default speed (25 MHz).
//! See docs/hw-specs/rpi5-bcm2712-soc.md §4.4.
//! The firmware's adjacent CFG/PHY settings are preserved. The only public write
//! interface is a Store-relative block device obtained by read-only discovery.
#![cfg(any(test, target_os = "none"))]

use core::cell::Cell;
use makepad_os_core::{
    drv::{Clock, Mmio},
    gpt::{self, LbaRead},
    hal::HalError,
    store::{BlockDevice, StoreSuperblock, STORE_BLOCK_SIZE, STORE_MIN_BLOCKS},
};

#[cfg(target_os = "none")]
#[path = "sdhci/hardware.rs"]
mod hardware;
#[cfg(target_os = "none")]
pub use hardware::{attach_irq, handle_irq, probe, SdStore};
#[cfg(test)]
#[path = "sdhci/tests.rs"]
mod tests;

pub const HOST: u64 = 0x10_00ff_f000;
const BLOCK_SIZE: u32 = 0x04;
const BLOCK_COUNT: u32 = 0x06;
const ARGUMENT: u32 = 0x08;
const TRANSFER_MODE: u32 = 0x0c;
const COMMAND: u32 = 0x0e;
const RESPONSE: u32 = 0x10;
const FIFO: u32 = 0x20;
const STATE: u32 = 0x24;
const CONTROL: u32 = 0x28;
const POWER: u32 = 0x29;
const CLOCK: u32 = 0x2c;
const TIMEOUT: u32 = 0x2e;
const RESET: u32 = 0x2f;
const STATUS: u32 = 0x30;
const STATUS_ENABLE: u32 = 0x34;
const SIGNAL_ENABLE: u32 = 0x38;
const CONTROL2: u32 = 0x3e;
const CAPABILITIES: u32 = 0x40;
const ADMA_ADDRESS: u32 = 0x58;
const VERSION: u32 = 0xfe;

const CMD_COMPLETE: u32 = 1;
const TRANSFER_COMPLETE: u32 = 2;
const WRITE_READY: u32 = 1 << 4;
const READ_READY: u32 = 1 << 5;
const ERROR: u32 = 0xffff_8000;
const CMD_TIMEOUT: u32 = 1 << 16;
const COMMAND_NS: u64 = 100_000_000;
/// The longest sleep between two looks at the status register, should an interrupt get lost.
const SLEEP_NS: u64 = 10_000_000;
/// Completions in a row without their interrupt before the waits go back to polling.
const MAX_MISSED: u8 = 3;

// HOST_CONTROL_1
const BUS_4BIT: u8 = 1 << 1;
const HIGH_SPEED: u8 = 1 << 2;
const ADMA2_64BIT: u8 = 3 << 3;
/// CAPABILITIES_0, SD Host Controller Simplified Specification §2.2.25.
const CAN_HIGH_SPEED: u32 = 1 << 21;

// CMD6 arguments, SD Physical Layer Simplified Specification §4.3.10: bit 31 switches rather
// than asks, and each of the six function groups has a nibble, 0xf leaving it as it is.
const ASK_HIGH_SPEED: u32 = 0x00ff_fff1;
const SET_HIGH_SPEED: u32 = 0x80ff_fff1;
const ASK_CURRENT: u32 = 0x00ff_ffff;

/// The 512-bit answer to CMD6, most significant byte first.
struct SwitchStatus([u8; 64]);

impl SwitchStatus {
    /// Bit 401: function group 1 has high speed.
    fn offers_high_speed(&self) -> bool { self.0[13] & 2 != 0 }
    /// Bits 379:376: the group 1 function selected, or that would be.
    fn is_high_speed(&self) -> bool { self.0[16] & 15 == 1 }
    /// Bit 273: high speed is busy. Structure version 0 (bits 375:368) does not report it.
    fn is_busy(&self) -> bool { self.0[17] != 0 && self.0[29] & 2 != 0 }
}

/// The interrupt handler's part: takes the level-triggered line down. The events stay in
/// STATUS for the waiting thread, which alone clears them.
fn silence(io: &impl Mmio) {
    io.w32(SIGNAL_ENABLE, 0);
    // The write must reach the controller before the end of interrupt.
    io.r32(SIGNAL_ENABLE);
}
const DATA_NS: u64 = 1_500_000_000;
const SECTOR: usize = 512;
const PER_BLOCK: u64 = (STORE_BLOCK_SIZE / SECTOR) as u64;

// One contiguous staging allocation. The first sector isolates the table
// from the payload on cache-line boundaries. Larger requests are streamed.
const DMA_ORDER: usize = 5;
const BATCH: usize = (4096 << DMA_ORDER) - SECTOR;
const DESCRIPTOR_BYTES: usize = 1 << 16;
const TABLE_BYTES: usize = BATCH.div_ceil(DESCRIPTOR_BYTES) * 16;
const _: () = assert!(TABLE_BYTES <= SECTOR && BATCH / SECTOR <= u16::MAX as usize);

pub(crate) enum Data<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl Data<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Read(b) => b.len(),
            Self::Write(b) => b.len(),
        }
    }

    fn chunk(&mut self, range: core::ops::Range<usize>) -> Data<'_> {
        match self {
            Self::Read(b) => Data::Read(&mut b[range]),
            Self::Write(b) => Data::Write(&b[range]),
        }
    }
}

/// The controller owns its DMA pages until transfer completion or confirmed reset.
pub(crate) trait Platform: Clock {
    fn reserve(&mut self) -> Option<u64>;
    fn publish(&mut self, table: &[u8], data: &Data<'_>);
    fn receive(&mut self, dst: &mut [u8]);
    fn quarantine(&mut self);
    /// Interrupts taken so far. None where a wait has to poll: no line attached yet, no thread
    /// to put to sleep, or interrupts masked (early boot, a panic).
    fn interrupts(&self) -> Option<u32>;
    /// Sleeps while the interrupt count is `seen`, at most `ns`.
    fn sleep(&self, seen: u32, ns: u64) -> Wake;
    /// Completions arrive without interrupts: `interrupts` is None from now on.
    fn detach_irq(&self);
}

pub(crate) enum Wake {
    Interrupt,
    Timeout,
    /// Somebody else wants the thread's attention: finish this wait without sleeping.
    Cancelled,
}

struct Adma {
    table_pa: u64,
    stride: usize,
}

impl Adma {
    fn encode<'a>(&self, bytes: usize, table: &'a mut [u8; TABLE_BYTES]) -> &'a [u8] {
        let count = bytes.div_ceil(DESCRIPTOR_BYTES);
        let table = &mut table[..count * self.stride];
        for (i, record) in table.chunks_exact_mut(self.stride).enumerate() {
            let at = i * DESCRIPTOR_BYTES;
            let pa = self.table_pa + (SECTOR + at) as u64;
            // A full 64 KiB transfer is represented by length zero.
            let len = (bytes - at).min(DESCRIPTOR_BYTES) as u16;
            let attr: u16 = 0x21 | if i + 1 == count { 2 } else { 0 };
            record[..2].copy_from_slice(&attr.to_le_bytes());
            record[2..4].copy_from_slice(&len.to_le_bytes());
            record[4..12].copy_from_slice(&pa.to_le_bytes());
            record[12..].fill(0);
        }
        table
    }
}

fn divider(base_hz: u32, limit_hz: u32) -> Result<u16, HalError> {
    if base_hz == 0 || limit_hz == 0 { return Err(HalError::InvalidArg); }
    let n = if base_hz <= limit_hz { 0 } else { base_hz.div_ceil(limit_hz).div_ceil(2) };
    if n > 1023 { return Err(HalError::Unsupported); }
    Ok((((n & 255) << 8) | ((n >> 8) << 6)) as u16)
}

fn capacity(csd: u128, block_addressed: bool) -> Result<u64, HalError> {
    match (csd >> 126, block_addressed) {
        (1, true) => Ok((((csd >> 48) as u64 & 0x3f_ffff) + 1) * 1024),
        (0, false) => {
            let bytes_log2 = (csd >> 80) as u32 & 15;
            let mult = (csd >> 47) as u32 & 7;
            let units = ((csd >> 62) as u64 & 4095) + 1;
            let bytes = units << (bytes_log2 + mult + 2);
            if bytes_log2 < 9 || bytes > 1 << 32 { return Err(HalError::Corrupt); }
            Ok(bytes / SECTOR as u64)
        }
        _ => Err(HalError::Corrupt),
    }
}

pub(crate) struct Card<M, P> {
    io: M,
    platform: P,
    sectors: u64,
    block_addressed: bool,
    adma: Option<Adma>,
    failed: bool,
    /// The transfer that failed was a write: what the card holds is unknown.
    write_failed: bool,
    base_hz: u32,
    /// The CSD has command class 10, the one with CMD6.
    can_switch: bool,
    high_speed: bool,
    missed: Cell<u8>,
}

impl<M, P> Card<M, P> {
    pub fn fast_path_active(&self) -> bool { self.adma.is_some() && !self.failed }
}

impl<M: Mmio, P: Platform> Card<M, P> {
    fn wait(&self, ns: u64, mut done: impl FnMut() -> Result<bool, HalError>) -> Result<(), HalError> {
        let start = self.platform.now_ns();
        while !done()? {
            if self.platform.now_ns().wrapping_sub(start) >= ns { return Err(HalError::Io); }
            core::hint::spin_loop();
        }
        Ok(())
    }

    fn reset(&self, mask: u8) -> Result<(), HalError> {
        self.io.w8(RESET, mask);
        self.wait(COMMAND_NS, || Ok(self.io.r8(RESET) & mask == 0))
    }

    fn clock(&self, base: u32, target: u32) -> Result<(), HalError> {
        let config = divider(base, target)? | 1;
        self.io.w16(CLOCK, 0);
        self.io.w16(CLOCK, config);
        self.wait(COMMAND_NS, || Ok(self.io.r16(CLOCK) & 2 != 0))?;
        self.io.w16(CLOCK, config | 4);
        Ok(())
    }

    /// Waits for an event and clears it. Command completions take microseconds and are polled.
    fn status(&self, bit: u32) -> Result<(), HalError> {
        let ns = if bit == CMD_COMPLETE { COMMAND_NS } else { DATA_NS };
        let mut may_sleep = bit != CMD_COMPLETE;
        let mut armed = false;
        let start = self.platform.now_ns();
        let result = loop {
            // Counted before the look at STATUS, so an interrupt in between ends the sleep.
            let seen = if may_sleep { self.platform.interrupts() } else { None };
            let status = self.io.r32(STATUS);
            if status & ERROR != 0 { break Err(HalError::Io); }
            if status & bit != 0 { break Ok(()); }
            let elapsed = self.platform.now_ns().wrapping_sub(start);
            if elapsed >= ns { break Err(HalError::Io); }
            let Some(seen) = seen else {
                core::hint::spin_loop();
                continue;
            };
            // An event that is already in STATUS raises the line at once.
            self.io.w32(SIGNAL_ENABLE, bit | ERROR);
            armed = true;
            match self.platform.sleep(seen, (ns - elapsed).min(SLEEP_NS)) {
                Wake::Interrupt => self.missed.set(0),
                Wake::Timeout => self.note_timeout(bit),
                Wake::Cancelled => may_sleep = false,
            }
        };
        if armed { self.io.w32(SIGNAL_ENABLE, 0); }
        result?;
        // Do not discard another event that arrived with this one.
        self.io.w32(STATUS, bit);
        Ok(())
    }

    /// The handler clears SIGNAL_ENABLE. An event with its signal still enabled never got there.
    fn note_timeout(&self, bit: u32) {
        if self.io.r32(STATUS) & (bit | ERROR) == 0 || self.io.r32(SIGNAL_ENABLE) == 0 { return; }
        self.missed.set(self.missed.get() + 1);
        if self.missed.get() == MAX_MISSED { self.platform.detach_irq(); }
    }

    fn command(&self, index: u16, arg: u32, mode: u16) -> Result<u32, HalError> {
        let response = match index {
            0 => 0,
            2 | 9 => 1 | (1 << 3), // R2, CRC only
            41 => 2, // OCR, no CRC or index
            7 => 3 | (3 << 3), // R1b
            _ => 2 | (3 << 3),
        };
        // Data commands waited before programming their block and DMA registers.
        if mode == 0 {
            let inhibit = if index == 7 { 3 } else { 1 };
            self.wait(COMMAND_NS, || Ok(self.io.r32(STATE) & inhibit == 0))?;
        }
        self.io.w32(STATUS, u32::MAX);
        self.io.w32(ARGUMENT, arg);
        self.io.w16(TRANSFER_MODE, mode);
        self.io.w16(COMMAND, (index << 8) | response | if mode != 0 { 1 << 5 } else { 0 });
        self.status(CMD_COMPLETE)?;
        if index == 7 { self.status(TRANSFER_COMPLETE)?; }
        Ok(self.io.r32(RESPONSE))
    }

    fn identify(&mut self) -> Result<(), HalError> {
        self.command(0, 0, 0)?;
        let hcs = match self.command(8, 0x1aa, 0) {
            Ok(echo) if echo & 0xfff == 0x1aa => 1 << 30,
            Err(_) if self.io.r32(STATUS) & 0xffff_0000 == CMD_TIMEOUT => {
                self.reset(2)?; // No CMD8 on pre-v2 SDSC cards.
                0
            }
            _ => return Err(HalError::Io),
        };
        let started = self.platform.now_ns();
        loop {
            self.command(55, 0, 0)?;
            let ocr = self.command(41, hcs | 0x00ff_8000, 0)?;
            if self.platform.now_ns().wrapping_sub(started) >= DATA_NS { return Err(HalError::Io); }
            if ocr & (1 << 31) != 0 {
                self.block_addressed = ocr & (1 << 30) != 0;
                break;
            }
            self.platform.wait(10_000_000);
        }
        self.command(2, 0, 0)?;
        let rca = self.command(3, 0, 0)? & 0xffff_0000;
        if rca == 0 { return Err(HalError::Corrupt); }
        let mut csd = u128::from(self.command(9, rca, 0)?);
        for i in 1..4 {
            csd |= u128::from(self.io.r32(RESPONSE + 4 * i)) << (32 * i);
        }
        // SDHCI drops the CRC and end bit, shifting the R2 response right by eight.
        csd <<= 8;
        self.sectors = capacity(csd, self.block_addressed)?;
        self.can_switch = csd & (1 << 94) != 0;
        self.command(7, rca, 0)?;
        if !self.block_addressed { self.command(16, SECTOR as u32, 0)?; }
        self.command(55, rca, 0)?;
        self.command(6, 2, 0)?;
        self.io.w8(CONTROL, BUS_4BIT);
        Ok(())
    }

    fn init(io: M, platform: P, emmc2_hz: u32) -> Result<Self, HalError> {
        let mut card = Self {
            io, platform, sectors: 0, block_addressed: false, adma: None, failed: false, write_failed: false,
            base_hz: emmc2_hz, can_switch: false, high_speed: false, missed: Cell::new(0),
        };
        card.start_default_speed()?;
        let host_can = card.io.r32(CAPABILITIES) & CAN_HIGH_SPEED != 0;
        if host_can && card.can_switch && card.raise_speed().is_err() {
            // The two sides may disagree about the timing. CMD0 takes the card back.
            card.start_default_speed()?;
        }
        card.select_dma();
        Ok(card)
    }

    /// From a controller in any state to a selected card on a 4-bit bus at 25 MHz.
    fn start_default_speed(&mut self) -> Result<(), HalError> {
        self.high_speed = false;
        self.reset(1)?;
        let version = self.io.r16(VERSION) & 255;
        let caps = self.io.r32(CAPABILITIES);
        if version < 2 || version == 255 || caps & (1 << 24) == 0 { return Err(HalError::Unsupported); }
        if self.io.r32(STATE) & (1 << 16) == 0 { return Err(HalError::NotFound); }
        self.base_hz = self.base_hz.max(((caps >> 8) & 255) * 1_000_000);
        self.io.w8(POWER, 15);
        self.platform.wait(1_000_000);
        self.clock(self.base_hz, 400_000)?;
        self.io.w32(SIGNAL_ENABLE, 0);
        self.io.w32(STATUS_ENABLE, u32::MAX);
        self.io.w8(TIMEOUT, 14);
        self.platform.wait(1_000_000);
        self.identify()?;
        self.clock(self.base_hz, 25_000_000)
    }

    /// Identifies the card again and goes on at 25 MHz after a transfer failed.
    fn fall_back(&mut self) -> Result<(), HalError> {
        self.start_default_speed()?;
        self.select_dma();
        self.failed = false;
        Ok(())
    }

    fn switch(&self, arg: u32) -> Result<SwitchStatus, HalError> {
        let mut status = [0; 64];
        self.begin_data(status.len(), 1)?;
        self.command(6, arg, 1 << 4)?;
        self.read_fifo(&mut status, 64)?;
        self.status(TRANSFER_COMPLETE)?;
        Ok(SwitchStatus(status))
    }

    /// Goes to 50 MHz if the card offers it. After an error the card's timing is unknown.
    fn raise_speed(&mut self) -> Result<(), HalError> {
        let offer = self.switch(ASK_HIGH_SPEED)?;
        if !offer.offers_high_speed() || !offer.is_high_speed() || offer.is_busy() { return Ok(()); }
        if !self.switch(SET_HIGH_SPEED)?.is_high_speed() { return Ok(()); }
        // The card changes its timing within eight clocks of the status block.
        self.platform.wait(1_000);
        self.io.w16(CLOCK, 0);
        self.io.w8(CONTROL, self.io.r8(CONTROL) | HIGH_SPEED);
        self.clock(self.base_hz, 50_000_000)?;
        // A CRC-protected block over all four lines proves the new timing.
        if !self.switch(ASK_CURRENT)?.is_high_speed() { return Err(HalError::Io); }
        self.high_speed = true;
        Ok(())
    }

    fn select_dma(&mut self) {
        let dma_caps = (1 << 19) | (1 << 28);
        if self.io.r32(CAPABILITIES) & dma_caps != dma_caps { return; }
        let reserved = self.adma.take().map(|dma| dma.table_pa);
        let Some(table_pa) = reserved.or_else(|| self.platform.reserve()) else { return };
        let v4 = (1 << 12) | (1 << 13);
        if self.io.r16(VERSION) & 255 >= 3 {
            self.io.w16(CONTROL2, self.io.r16(CONTROL2) | v4);
        }
        let mode = self.io.r16(CONTROL2) & v4;
        // Controllers retaining v3 mode use packed 12-byte descriptors.
        if mode == 0 || mode == v4 {
            self.io.w8(CONTROL, self.io.r8(CONTROL) | ADMA2_64BIT);
            self.adma = Some(Adma { table_pa, stride: if mode == v4 { 16 } else { 12 } });
        }
    }

    /// Waits for idle lines and programs the block registers of the next data command.
    fn begin_data(&self, block: usize, count: usize) -> Result<(), HalError> {
        self.wait(DATA_NS, || {
            let state = self.io.r32(STATE);
            if state & (1 << 16) == 0 { return Err(HalError::NotFound); }
            Ok(state & 3 == 0)
        })?;
        self.io.w16(BLOCK_SIZE, block as u16);
        self.io.w16(BLOCK_COUNT, count as u16);
        Ok(())
    }

    fn read_fifo(&self, dst: &mut [u8], block: usize) -> Result<(), HalError> {
        for block in dst.chunks_exact_mut(block) {
            self.status(READ_READY)?;
            for word in block.chunks_exact_mut(4) {
                word.copy_from_slice(&self.io.r32(FIFO).to_le_bytes());
            }
        }
        Ok(())
    }

    fn transfer_chunk(&mut self, arg: u32, data: Data<'_>) -> Result<(), HalError> {
        let count = data.len() / SECTOR;
        let read = matches!(data, Data::Read(_));
        let index = match (read, count > 1) {
            (true, false) => 17,
            (true, true) => 18,
            (false, false) => 24,
            (false, true) => 25,
        };
        self.begin_data(SECTOR, count)?;
        let mut mode = 1 << 1;
        if read { mode |= 1 << 4; }
        if count > 1 { mode |= (1 << 5) | (1 << 2); } // Auto-CMD12
        if let Some(dma) = &self.adma {
            self.platform.publish(dma.encode(data.len(), &mut [0; TABLE_BYTES]), &data);
            self.io.w64(ADMA_ADDRESS, dma.table_pa);
            mode |= 1;
        }
        self.command(index, arg, mode)?;
        if self.adma.is_some() {
            self.status(TRANSFER_COMPLETE)?;
            if let Data::Read(dst) = data { self.platform.receive(dst); }
        } else {
            match data {
                Data::Read(dst) => self.read_fifo(dst, SECTOR)?,
                Data::Write(src) => {
                    for sector in src.chunks_exact(SECTOR) {
                        self.status(WRITE_READY)?;
                        for word in sector.chunks_exact(4) {
                            self.io.w32(FIFO, u32::from_le_bytes(word.try_into().unwrap()));
                        }
                    }
                }
            }
            self.status(TRANSFER_COMPLETE)?;
        }
        Ok(())
    }

    fn transfer(&mut self, mut lba: u64, mut data: Data<'_>) -> Result<(), HalError> {
        if self.failed { return Err(HalError::Io); }
        let bytes = data.len();
        if bytes == 0 || bytes % SECTOR != 0 || lba.checked_add((bytes / SECTOR) as u64).is_none_or(|n| n > self.sectors) {
            return Err(HalError::InvalidArg);
        }
        for at in (0..bytes).step_by(BATCH) {
            let len = BATCH.min(bytes - at);
            let addr = if self.block_addressed { lba } else { lba * SECTOR as u64 };
            let arg = u32::try_from(addr).map_err(|_| HalError::InvalidArg)?;
            if let Err(e) = self.transfer_chunk(arg, data.chunk(at..at + len)) {
                // A failed command may still own the descriptor table or have
                // partially written the card. Only `Partition::recover` goes on from here.
                self.failed = true;
                self.write_failed |= matches!(data, Data::Write(_));
                if self.reset(1).is_err() && self.adma.take().is_some() { self.platform.quarantine(); }
                return Err(e);
            }
            lba += (len / SECTOR) as u64;
        }
        Ok(())
    }
}

impl<M: Mmio, P: Platform> LbaRead for Card<M, P> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.transfer(lba, Data::Read(buf))
    }
}

enum Window {
    Gpt(gpt::WriteWindow),
    Mbr { first: u64, blocks: u64 },
}

impl Window {
    fn first_lba(&self) -> u64 {
        match self {
            Self::Gpt(w) => w.first_lba(),
            Self::Mbr { first, .. } => *first,
        }
    }

    fn blocks(&self) -> u64 {
        match self {
            Self::Gpt(w) => w.blocks_4k(),
            Self::Mbr { blocks, .. } => *blocks,
        }
    }

    fn lba(&self, block: u64, bytes: usize) -> Result<u64, HalError> {
        match self {
            Self::Gpt(w) => w.block_range(block, bytes),
            Self::Mbr { first, blocks } => {
                if bytes == 0 || bytes % STORE_BLOCK_SIZE != 0
                    || block.checked_add((bytes / STORE_BLOCK_SIZE) as u64).is_none_or(|end| end > *blocks) {
                    return Err(HalError::InvalidArg);
                }
                Ok(first + block * PER_BLOCK)
            }
        }
    }
}

fn discover(dev: &mut impl LbaRead, sectors: u64) -> Result<Window, HalError> {
    let mut head = [0; 2 * SECTOR];
    dev.read(0, &mut head)?;
    if head[510..512] != [0x55, 0xaa] { return Err(HalError::NotFound); }
    let mut scratch = [0; STORE_BLOCK_SIZE];
    let entries = head[gpt::MBR_RECORDS_AT..gpt::MBR_SIGNATURE_AT].chunks_exact(gpt::MBR_RECORD_LEN);
    if head[SECTOR..SECTOR + 8] == gpt::GPT_SIGNATURE || entries.clone().any(|e| e[4] == gpt::MBR_TYPE_PROTECTIVE) {
        // Never reinterpret a refused GPT or hybrid disk as writable MBR.
        let ns = gpt::NsGeometry { lba_count: sectors, lba_shift: 9 };
        return gpt::examine(dev, &ns, &mut scratch).map(Window::Gpt).map_err(|why| match why {
            gpt::GptRefusal::NoStorePartition => HalError::NotFound,
            _ => HalError::Corrupt,
        });
    }

    // MBR has no Store GUID. Check every nonempty primary extent for overlap,
    // then require exactly one partition bearing a CRC-valid Store superblock.
    let mut ranges = [(0, 0); 4];
    for (i, entry) in entries.enumerate() {
        if entry.iter().all(|&b| b == 0) { continue; }
        let first = u64::from(u32::from_le_bytes(entry[8..12].try_into().unwrap()));
        let len = u64::from(u32::from_le_bytes(entry[12..16].try_into().unwrap()));
        let end = first + len;
        if entry[4] == 0 || first == 0 || len == 0 || end > sectors
            || ranges[..i].iter().any(|&(lo, hi)| first < hi && lo < end) {
            return Err(HalError::Corrupt);
        }
        ranges[i] = (first, end);
    }
    let mut found = None;
    for (first, end) in ranges {
        let blocks = (end - first) / PER_BLOCK;
        if blocks < STORE_MIN_BLOCKS { continue; }
        let mut latest: Option<StoreSuperblock> = None;
        for slot in 0..2 {
            dev.read(first + slot * PER_BLOCK, &mut scratch)?;
            if let Some(sb) = StoreSuperblock::decode(&scratch, slot, blocks) {
                if latest.is_none_or(|old| sb.generation > old.generation) { latest = Some(sb); }
            }
        }
        if let Some(sb) = latest {
            if found.is_some() { return Err(HalError::Corrupt); }
            found = Some(Window::Mbr { first, blocks: sb.total_blocks });
        }
    }
    found.ok_or(HalError::NotFound)
}

pub struct Partition<M, P> {
    pub(crate) host: Card<M, P>,
    window: Window,
}

/// Finds the Store. The partition tables and superblocks are the first real traffic at 50 MHz:
/// a card or socket that cannot keep it up gets a second chance at 25 MHz.
fn open<M: Mmio, P: Platform>(io: M, platform: P, emmc2_hz: u32) -> Result<Partition<M, P>, HalError> {
    let mut host = Card::init(io, platform, emmc2_hz)?;
    let sectors = host.sectors;
    let mut window = discover(&mut host, sectors);
    if host.failed && host.high_speed {
        host.fall_back()?;
        let sectors = host.sectors;
        window = discover(&mut host, sectors);
    }
    Ok(Partition { host, window: window? })
}

impl<M, P> Partition<M, P> {
    pub fn first_lba(&self) -> u64 { self.window.first_lba() }
    pub fn is_writable(&self) -> bool { !self.host.failed }
    pub fn clock_mhz(&self) -> u32 { if self.host.high_speed { 50 } else { 25 } }

    /// Takes the card up again, at 25 MHz, after a failed read. A failed write is final, and so
    /// is another card in the socket.
    pub(crate) fn recover(&mut self) -> Result<(), HalError> where M: Mmio, P: Platform {
        if !self.host.failed { return Ok(()); }
        if self.host.write_failed { return Err(HalError::Io); }
        let sectors = self.host.sectors;
        self.host.fall_back()?;
        if self.host.sectors != sectors {
            self.host.failed = true;
            return Err(HalError::Io);
        }
        Ok(())
    }
}

impl<M: Mmio, P: Platform> BlockDevice for Partition<M, P> {
    fn block_count(&self) -> u64 { self.window.blocks() }

    fn read_blocks(&mut self, start: u64, dst: &mut [u8]) -> Result<(), HalError> {
        self.host.read(self.window.lba(start, dst.len())?, dst)
    }

    fn write_blocks(&mut self, start: u64, src: &[u8]) -> Result<(), HalError> {
        self.host.transfer(self.window.lba(start, src.len())?, Data::Write(src))
    }

    fn flush(&mut self) -> Result<(), HalError> {
        // All commands are synchronous. DAT inhibit must also drop after a write.
        if self.host.failed { return Err(HalError::Io); }
        self.host.wait(DATA_NS, || Ok(self.host.io.r32(STATE) & 3 == 0))
    }
}

//! What the MicroDuck's kernel writes to its eMMC: the boot log, and for a permanent boot its own image and
//! one counter of the loader.
//!
//! The boot log, rk3566.microduck-face-board-v1 "Boot log file": this
//! board loses its DRAM in a reset, so `ramoops` alone tells the stock system nothing.
//!
//! The log goes into the sectors of `/boot/makepados.log` in slot A, a file the stock system has
//! made and marked beforehand. Everything on the way to it is only read, and any doubt leaves the
//! disk untouched. The one write, [`Card::write`], takes a [`Writable`], which only a checked [`Region`],
//! [`ImageFile`] or [`EnvRegion`] gives out; there is no way to name another sector. The loader has just read the kernel from this card, so the
//! controller is used as it was left: no clock, bus mode or tuning is changed, and no DMA is used.
//!
//! Between the file's marks, every sector is a record with its own generation and CRC. New text
//! always goes into new records, over the oldest ones, so a write that is cut short loses only itself.
//!
//! [`Access`] replaces the image in slot A's `/boot/Image-makepados`, a file of a fixed size that exists
//! already, so nothing of the file system changes. Ahead of that, and once the new image has been read back,
//! it sets the loader's `BOOT_A_LEFT` in the first sector of p2: 0 sends every reset to the stock system in
//! slot B, 1 gives slot A one boot.
//!
//! [`stock_files`] and [`stock_read_file`] also look up files of the stock system in slot B, and only ever
//! read there.
//!
//! The waits for the card's data and for the end of a write sleep on the controller's interrupt where the
//! [`MmioSpace`] can do that. Its signal goes out only meanwhile. Everywhere else, so early in the boot and once
//! the kernel fails, they poll. An answer to a command takes a microsecond and is always polled.
//!
//! Registers: SD Host Controller Simplified Specification. Commands and `EXT_CSD`: JESD84-B51.
#![forbid(unsafe_code)]

use super::{cru::Cru, wdog::Armed};
use core::{cell::Cell, ops::{DerefMut, Range}, sync::atomic::{AtomicBool, AtomicU32, Ordering}};
use makepad_os_core::{gpt::{self, GptRefusal, LbaRead, NsGeometry}, hal::HalError, lz4_boot::crc32_ieee, ota::Sha256, rk3566_ota::{Arm64ImageHeader, ImageError, MAX_TRANSFER_BYTES},
    uboot_env::{BootState, EnvError, UbootEnv, ENV_BYTES, ENV_SECTORS}};
use makepad_os_rk3399_soc::mmio::{poll_until, MmioSpace};

pub const BASE: u64 = 0xfe31_0000;
const BLOCK: u64 = BASE + 0x04;
const ARGUMENT: u64 = BASE + 0x08;
/// The transfer mode, and the command in the upper half: writing it starts the command.
const COMMAND: u64 = BASE + 0x0c;
const RESPONSE: u64 = BASE + 0x10;
const FIFO: u64 = BASE + 0x20;
const STATE: u64 = BASE + 0x24;
/// The bus width and, in the second byte, the bus power.
const CONTROL: u64 = BASE + 0x28;
/// The clock control, the data timeout and the software reset.
const CLOCK: u64 = BASE + 0x2c;
const STATUS: u64 = BASE + 0x30;
const STATUS_ENABLE: u64 = BASE + 0x34;
const SIGNAL_ENABLE: u64 = BASE + 0x38;
/// The second host control, in the upper half: the bus mode and its tuning.
const CONTROL_2: u64 = BASE + 0x3c;

/// The command line is in use, and that or a data line is.
const COMMAND_INHIBIT: u32 = 1;
const INHIBIT: u32 = 3;
/// The internal clock runs, is stable, and reaches the card.
const CLOCK_ON: u32 = 7;
const RESET_LINES: u32 = 3 << 25;
/// A reset of the lines or of all of the controller has not ended.
const RESETTING: u32 = 7 << 24;
const COMMAND_DONE: u32 = 1 << 0;
const TRANSFER_DONE: u32 = 1 << 1;
const WRITE_READY: u32 = 1 << 4;
const READ_READY: u32 = 1 << 5;
/// The summary bit and every error behind it.
const ERRORS: u32 = 0xffff_8000;
/// Nobody answered the command: its timeout and no other error.
const NO_ANSWER: u32 = 1 << 16 | 1 << 15;
/// The events above and every error the specification names, to its response error in bit 27.
const EVENTS: u32 = 0x0fff_0000 | COMMAND_DONE | TRANSFER_DONE | WRITE_READY | READ_READY;
/// The events that the card takes its time for: the data of a read, and the end of a write with its storing.
const SLOW: u32 = READ_READY | TRANSFER_DONE;
/// One block of 512 bytes. The upper bits of the size only matter to DMA.
const ONE_BLOCK: u32 = 1 << 16 | 0x7200;
/// Transfer mode: card to host. No DMA, no block count, no automatic command.
const TO_HOST: u32 = 1 << 4;
/// Command flags: a 48-bit answer with its index and CRC checked, and a data phase.
const ANSWER: u32 = 0x1a;
const DATA: u32 = 1 << 5;
/// The same: an abort, which may go out while the data lines are in use, and the card may be busy after it.
const ABORT: u32 = 0xc1;

const COMMAND_US: u64 = 100_000;
const DATA_US: u64 = 1_000_000;
/// Everything `open` does ends in this time.
const OPEN_US: u64 = 5_800_000;
/// The same for `stock_files`, on top of which comes `COMMAND_US` to leave the card ready.
const LOOK_US: u64 = 1_400_000;
/// One sector's write, until the card has stored it. A failing kernel waits longer than this for
/// another core's write (`headless`).
const WRITE_US: u64 = 1_000_000;
/// A flush starts no write later than this, and so takes less than 6 s. The watchdog has 22 s.
const LAST_WRITE_US: u64 = 4_800_000;
/// No CMD24 is sent with less than this left before the reset: `WRITE_US`, `COMMAND_US` to free the
/// lines after a failure, and the rest for a slow card to store it.
const SETTLE_US: u64 = 2_500_000;

const READ_EXT_CSD: u32 = 8;
const STOP_TRANSMISSION: u32 = 12;
const SEND_STATUS: u32 = 13;
const READ_BLOCK: u32 = 17;
const WRITE_BLOCK: u32 = 24;

/// Every error of the card's status word.
const CARD_ERRORS: u32 = 0xfff9_a080;
/// The state field and "ready for data", and what they are when the card waits for a transfer.
const CARD_STATE: u32 = 0xf << 9 | 1 << 8;
const CARD_READY: u32 = 4 << 9 | 1 << 8;
/// The state field alone: the card sends a block, or waits for the rest of one.
const STATE_FIELD: u32 = 0xf << 9;
const SENDING: u32 = 5 << 9;
const RECEIVING: u32 = 6 << 9;
/// The address a host gives an eMMC is its own choice; 1 is the card's default.
const ADDRESSES: [u32; 2] = [1, 2];
/// `EXT_CSD` bytes, and the bits of each that must be 0. Native 4 KiB sectors and queued commands
/// rule out the commands used here, and with a cache "ready" does not mean stored. An exception is a
/// fault or a lack of room, but for bit 0, the card's wish for time to clean up.
const MODES: [(usize, u8, &str); 5] = [(61, 0xff, "DATA_SECTOR_SIZE"), (15, 0xff, "CMDQ_MODE_EN"), (33, 0xff, "CACHE_CTRL"),
    (54, 0xfe, "EXCEPTION_EVENTS_STATUS"), (55, 0xff, "EXCEPTION_EVENTS_STATUS")];
/// `EXT_CSD`: the reliable-write settings. Bit 0 of the first is `WR_DATA_REL_USR`.
const WR_REL_SET: usize = 167;
const REL_WR_SEC_C: usize = 222;
/// `EXT_CSD`: the card's bus mode.
const HS_TIMING: usize = 185;
/// `EXT_CSD`: which hardware partition is accessed (0: the user area), and its sector count.
const PARTITION_ACCESS: usize = 179;
const SECTOR_COUNT: usize = 212;
/// Up to 2 GiB a card is addressed in bytes.
const BYTE_ADDRESSED: u32 = 4 << 20;

pub const SECTOR: usize = 512;
type Sector = [u8; SECTOR];

/// Why there is no log on the card, or no longer one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The SoC has the controller's clocks stopped, or holds it or its bus in reset.
    Gated,
    /// The loader left no running clock: the clock register.
    Clock(u32),
    /// The bus width, power and mode contradict each other, or tuning is under way: both host controls.
    Control(u32, u32),
    /// The card's bus mode is a reserved one, or not one of these host controls: `HS_TIMING` and both.
    Timing(u8, u32, u32),
    /// The controller holds an error nobody has dealt with: the interrupt status.
    Host(u32),
    /// A line stayed busy before this command.
    Busy(u32),
    /// The command, or its data, failed: the interrupt status, without an error bit on a timeout.
    Command(u32, u32),
    /// The same, and the controller did not reset its lines after it.
    Stuck(u32, u32),
    /// The time for the whole operation was over at this command.
    Deadline(u32),
    /// The card reports an error, or never got ready: its status word.
    Card(u32),
    /// The card is in a mode this driver does not write in: the `EXT_CSD` byte and its value.
    Mode(&'static str, u8),
    /// `WR_DATA_REL_USR` is required but clear: `WR_REL_SET`.
    Reliability(u8),
    /// Not the user area of a card addressed in sectors.
    Geometry,
    Table(GptRefusal),
    /// The table is sound but not the one this board has.
    Slots,
    /// The file system in a slot, or the way to a file in it.
    Ext4(&'static str),
    /// The file is not marked as a log at this very place.
    Mark(&'static str),
    /// Another core kept the log to itself, in the middle of a write.
    Held,
    /// The loader's environment is not where this board has it, or not one that is safe to change.
    Env(&'static str),
    /// The loader's environment is damaged, or leaves no way back to slot B.
    EnvEdit(EnvError),
    /// Not an image for this board.
    Image(ImageError),
    /// This sector of the image or the environment does not hold what was written to it.
    ReadBack(u32),
    /// The kernel stops, and nothing but its last words is written any more.
    Stopped,
}

fn le16(b: &[u8], at: usize) -> u16 { u16::from_le_bytes([b[at], b[at + 1]]) }
fn le32(b: &[u8], at: usize) -> u32 { u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) }

/// CRC-32C as ext4 chains it: from any state, and not inverted at the end.
fn crc32c(state: u32, bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut n = 0;
        while n < 256 {
            let (mut c, mut bit) = (n as u32, 0);
            while bit < 8 {
                c = c >> 1 ^ if c & 1 != 0 { 0x82f6_3b78 } else { 0 };
                bit += 1;
            }
            table[n] = c;
            n += 1;
        }
        table
    };
    bytes.iter().fold(state, |c, &b| TABLE[usize::from(c as u8 ^ b)] ^ c >> 8)
}

/// Whether the host controls describe a bus that can exist. A clear power bit is let through, as
/// only a card that has power answers.
fn is_plain_bus(control: u32, control_2: u32) -> bool {
    const POWERED: u32 = 1 << 8;
    const TUNING: u32 = 1 << 22;
    let (four, eight) = (control & 1 << 1 != 0, control & 1 << 5 != 0);
    let voltage = control >> 9 & 7;
    // 3 is HS200, 4 double data rate and 7 this controller's HS400. No card has them on one line.
    let mode_fits = match control_2 >> 16 & 7 {
        0..=2 => true,
        3 | 4 => four || eight,
        7 => eight,
        _ => false,
    };
    !(four && eight) && mode_fits && control_2 & TUNING == 0 && (control & POWERED == 0 || voltage >= 5)
}

/// Whether the card's bus mode exists and is one these host controls serve. With HS200 the host may
/// name a slower mode, as both send one bit per clock.
fn is_card_mode(hs_timing: u8, [control, control_2]: [u32; 2]) -> bool {
    let (four, eight) = (control & 1 << 1 != 0, control & 1 << 5 != 0);
    let host = control_2 >> 16 & 7;
    // The upper half is the driver strength.
    match hs_timing & 0xf {
        0 => host <= 2,
        1 => host <= 2 || host == 4,
        2 => (four || eight) && host <= 3,
        3 => eight && host == 7,
        _ => false,
    }
}

/// How the loader left the bus, and what the card says about its writes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Setup {
    /// Both host controls.
    pub control: [u32; 2],
    pub hs_timing: u8,
    pub wr_rel_set: u8,
    pub rel_wr_sec_c: u8,
}

/// The eMMC as the loader left it.
#[derive(Clone)]
struct Card<M> {
    io: M,
    address: u32,
    sectors: u64,
    /// When the operation under way must end, on `io`'s clock.
    limit: u64,
    /// When even its cleanup must have ended. Before a reset, that is when the reset comes.
    until: u64,
    setup: Setup,
    /// Why the last sector could not be read: `LbaRead` has no room for it.
    unread: Option<Fault>,
    /// What is under way ends as it should, even if `io` says to stop: a write, and leaving the card ready.
    finishes: bool,
}

impl<M: MmioSpace> Card<M> {
    /// Takes over a card in its transfer state, for up to `within_us`. Nothing is written to it, here or by any read.
    fn open(io: M, within_us: u64, require_wr_rel_usr: bool) -> Result<Self, Fault> {
        // A register of a stopped block hangs the bus, so this comes before the first access.
        if !Cru::new(&io).is_emmc_running() { return Err(Fault::Gated); }
        let clock = io.read32(CLOCK);
        if clock & CLOCK_ON != CLOCK_ON || clock & RESETTING != 0 { return Err(Fault::Clock(clock)); }
        let control = [io.read32(CONTROL), io.read32(CONTROL_2)];
        if !is_plain_bus(control[0], control[1]) { return Err(Fault::Control(control[0], control[1])); }
        // The interrupt line stays quiet but for the sleeps in `wait`.
        io.write32(SIGNAL_ENABLE, 0);
        io.write32(STATUS_ENABLE, EVENTS);
        let limit = io.now_us() + within_us;
        let mut card = Self { io, address: 0, sectors: 0, limit, until: limit + COMMAND_US, setup: Setup { control, ..Setup::default() }, unread: None, finishes: false };
        let mut answered = Err(Fault::Geometry);
        for address in ADDRESSES {
            card.address = address;
            answered = card.status();
            // Only silence means that the card has another address.
            if !matches!(answered, Err(Fault::Command(_, NO_ANSWER))) { break; }
        }
        answered?;
        card.settle()?;
        let mut ext_csd = [0; SECTOR];
        card.receive(READ_EXT_CSD, 0, &mut ext_csd)?;
        for (at, bits, name) in MODES {
            if ext_csd[at] & bits != 0 { return Err(Fault::Mode(name, ext_csd[at])); }
        }
        let sectors = le32(&ext_csd, SECTOR_COUNT);
        if ext_csd[PARTITION_ACCESS] & 7 != 0 || sectors <= BYTE_ADDRESSED { return Err(Fault::Geometry); }
        card.setup = Setup { hs_timing: ext_csd[HS_TIMING], wr_rel_set: ext_csd[WR_REL_SET], rel_wr_sec_c: ext_csd[REL_WR_SEC_C], ..card.setup };
        if !is_card_mode(ext_csd[HS_TIMING], control) { return Err(Fault::Timing(ext_csd[HS_TIMING], control[0], control[1])); }
        if require_wr_rel_usr && ext_csd[WR_REL_SET] & 1 == 0 { return Err(Fault::Reliability(ext_csd[WR_REL_SET])); }
        card.sectors = u64::from(sectors);
        Ok(card)
    }

    /// `us`, or what is left of the operation's time.
    fn left(&self, us: u64) -> u64 { us.min(self.limit.saturating_sub(self.io.now_us())) }

    /// Whether the kernel fails, and the card is for its last words.
    fn is_stopped(&self) -> bool { !self.finishes && self.io.must_stop() }

    /// Frees the lines for the next command after `fault`, which left the interrupt status `status`.
    fn free_lines(&self, index: u32, status: u32, fault: Fault) -> Fault {
        self.io.write32(CLOCK, self.io.read32(CLOCK) | RESET_LINES);
        let left = COMMAND_US.min(self.until.saturating_sub(self.io.now_us()));
        if poll_until(&self.io, left, || self.io.read32(CLOCK) & RESET_LINES == 0).is_err() { return Fault::Stuck(index, status); }
        self.io.write32(STATUS, u32::MAX);
        fault
    }

    /// Waits for `event`, and takes it.
    fn wait(&self, index: u32, event: u32, timeout_us: u64) -> Result<(), Fault> {
        let status = Cell::new(0);
        let is_over = || {
            status.set(self.io.read32(STATUS));
            status.get() & (event | ERRORS) != 0 || self.is_stopped()
        };
        let end = self.io.now_us() + self.left(timeout_us);
        let left = || end.saturating_sub(self.io.now_us());
        if event & SLOW != 0 {
            // An event that nobody waits for must not hold the line up.
            let arm = |on| self.io.write32(SIGNAL_ENABLE, if on { EVENTS & (event | ERRORS) } else { 0 });
            while !is_over() && left() != 0 && self.io.wait_irq(left(), &arm, &is_over) {}
        }
        let _ = poll_until(&self.io, left(), is_over);
        let status = status.get();
        if status & ERRORS == 0 && status & event != 0 {
            self.io.write32(STATUS, event);
            return Ok(());
        }
        let fault = if status & ERRORS == 0 && self.is_stopped() { Fault::Stopped } else { Fault::Command(index, status) };
        Err(self.free_lines(index, status, fault))
    }

    /// Sends a command and returns the card's status word.
    fn command(&self, index: u32, argument: u32, flags: u32) -> Result<u32, Fault> {
        self.prepare(index, argument, flags)?;
        self.send(index, flags)
    }

    /// Everything before a command starts, with the wait for the lines.
    fn prepare(&self, index: u32, argument: u32, flags: u32) -> Result<(), Fault> {
        if self.left(1) == 0 { return Err(Fault::Deadline(index)); }
        let data = flags & DATA << 16 != 0;
        // A card that is still busy on the data lines can say so.
        let inhibit = if data { INHIBIT } else { COMMAND_INHIBIT };
        let free = poll_until(&self.io, self.left(DATA_US), || self.is_stopped() || self.io.read32(STATE) & inhibit == 0);
        if self.is_stopped() { return Err(Fault::Stopped); }
        if free.is_err() {
            return Err(if self.left(1) == 0 { Fault::Deadline(index) } else { Fault::Busy(index) });
        }
        let old = self.io.read32(STATUS);
        if old & ERRORS != 0 { return Err(Fault::Host(old)); }
        self.io.write32(STATUS, old);
        if data { self.io.write32(BLOCK, ONE_BLOCK); }
        self.io.write32(ARGUMENT, argument);
        Ok(())
    }

    /// Starts the command that `prepare` has made ready.
    fn send(&self, index: u32, flags: u32) -> Result<u32, Fault> {
        let data = flags & DATA << 16 != 0;
        self.io.write32(COMMAND, index << 24 | ANSWER << 16 | flags);
        self.wait(index, COMMAND_DONE, COMMAND_US)?;
        let answer = self.io.read32(RESPONSE);
        if answer & CARD_ERRORS == 0 { return Ok(answer); }
        // The controller still waits for the data of a refused transfer.
        Err(if data { self.free_lines(index, answer, Fault::Card(answer)) } else { Fault::Card(answer) })
    }

    fn status(&self) -> Result<u32, Fault> { self.command(SEND_STATUS, self.address << 16, 0) }

    /// Until the card has programmed what it got and waits for the next transfer.
    fn settle(&self) -> Result<(), Fault> {
        let mut last = Ok(0);
        let _ = poll_until(&self.io, self.left(DATA_US), || {
            last = self.status();
            !matches!(last, Ok(s) if s & CARD_STATE != CARD_READY)
        });
        match last? {
            s if s & CARD_STATE == CARD_READY => Ok(()),
            s => Err(Fault::Card(s)),
        }
    }

    /// Ends whatever a transfer has left in the controller and the card, which then waits for the next one.
    /// Within the time there is, and again after a failure.
    fn recover(&mut self) -> Result<(), Fault> {
        let mut aborted = false;
        loop {
            // Whatever the controller still waits for. This does not reach the card.
            let freed = self.free_lines(SEND_STATUS, 0, Fault::Deadline(SEND_STATUS));
            let settled = if matches!(freed, Fault::Stuck(..)) { Err(freed) } else {
                if !aborted && matches!(self.status(), Ok(s) if matches!(s & STATE_FIELD, SENDING | RECEIVING)) {
                    // Nobody takes or sends the rest of that block. If the card has ended it meanwhile, this is
                    // an error, which the next round clears.
                    aborted = true;
                    let _ = self.command(STOP_TRANSMISSION, 0, ABORT << 16);
                    self.free_lines(STOP_TRANSMISSION, 0, Fault::Deadline(STOP_TRANSMISSION));
                }
                self.settle()
            };
            if matches!(settled, Ok(()) | Err(Fault::Stopped)) || self.left(1) == 0 { return settled; }
            self.io.delay_us(self.left(1000));
        }
    }

    /// Leaves the card ready for its next user after a failure, if it gets so in a moment.
    fn leave_ready(&mut self) {
        self.allow(COMMAND_US);
        self.finishes = true;
        let _ = self.recover();
        self.finishes = false;
    }

    fn receive(&mut self, index: u32, argument: u32, to: &mut Sector) -> Result<(), Fault> {
        const FLAGS: u32 = DATA << 16 | TO_HOST;
        self.prepare(index, argument, FLAGS)?;
        let received = self.send(index, FLAGS).and_then(|_| {
            self.wait(index, READ_READY, DATA_US)?;
            for word in to.chunks_exact_mut(4) { word.copy_from_slice(&self.io.read32(FIFO).to_le_bytes()); }
            self.wait(index, TRANSFER_DONE, DATA_US)
        });
        // The kernel's last words come right after this.
        if received == Err(Fault::Stopped) { self.leave_ready(); }
        received
    }

    /// Gives what comes next up to `us`, within the time there is for everything.
    fn allow(&mut self, us: u64) { self.limit = self.until.min(self.io.now_us() + us); }

    /// Writes one sector: the only write there is.
    /// `latch` says that the card may be storing it until the card has said that it is done. Once begun, it is
    /// not stopped.
    fn write(&mut self, to: Writable, from: &Sector, latch: &Latch) -> Result<(), Fault> {
        self.finishes = true;
        let written = self.write_whole(to, from, latch);
        self.finishes = false;
        written
    }

    fn write_whole(&mut self, Writable(lba): Writable, from: &Sector, latch: &Latch) -> Result<(), Fault> {
        self.limit = self.until.min(self.io.now_us() + WRITE_US);
        latch.programming.store(true, Ordering::Release);
        self.prepare(WRITE_BLOCK, lba, DATA << 16)?;
        // The wait for the lines may have used up the time that was there before it.
        if self.until.saturating_sub(self.io.now_us()) < SETTLE_US {
            latch.programming.store(false, Ordering::Release);
            return Err(Fault::Deadline(WRITE_BLOCK));
        }
        self.send(WRITE_BLOCK, DATA << 16)?;
        self.wait(WRITE_BLOCK, WRITE_READY, DATA_US)?;
        for word in from.chunks_exact(4) { self.io.write32(FIFO, le32(word, 0)); }
        self.wait(WRITE_BLOCK, TRANSFER_DONE, DATA_US)?;
        self.settle()?;
        latch.programming.store(false, Ordering::Release);
        Ok(())
    }
}

impl<M: MmioSpace> LbaRead for Card<M> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let (sectors, rest) = buf.as_chunks_mut::<SECTOR>();
        if !rest.is_empty() { return Err(HalError::InvalidArg); }
        for (lba, sector) in (lba..).zip(sectors) {
            let lba = u32::try_from(lba).ok().filter(|&l| u64::from(l) < self.sectors).ok_or(HalError::InvalidArg)?;
            if let Err(fault) = self.receive(READ_BLOCK, lba, sector) {
                self.unread = Some(fault);
                return Err(HalError::Io);
            }
        }
        Ok(())
    }
}

/// The unique GUIDs of p5 and p6, in the table's byte order.
pub const SLOT_A: [u8; 16] = [0x00, 0x00, 0x4e, 0x61, 0, 0, 0x53, 0x4b, 0x80, 0x00, 0x1d, 0x28, 0x00, 0x00, 0x54, 0xa9];
pub const SLOT_B: [u8; 16] = [0x01, 0x00, 0x4e, 0x61, 0, 0, 0x53, 0x4b, 0x80, 0x00, 0x1d, 0x28, 0x00, 0x00, 0x54, 0xa9];
/// Each slot's size: 4 GiB.
pub const SLOT_SECTORS: u64 = 4 << 21;
/// The table entries of p5 and p6.
const SLOTS: [(u32, [u8; 16], &[u8]); 2] = [(4, SLOT_A, b"rootfs_a"), (5, SLOT_B, b"rootfs_b")];
/// More than the board's seven partitions. A table with even more is not this board's.
const MOST_PARTITIONS: usize = 16;
/// The sectors either entry array must have to itself, however few it uses.
const ARRAY_SECTORS: u64 = 32;

/// A sector this kernel may write. Made only by [`Region::writable`], [`ImageFile::writable`] and
/// [`EnvRegion::first`], from places that the partition table and the file system have confirmed.
#[derive(Clone, Copy)]
struct Writable(u32);

/// The table entry of p2, its name and its sectors.
const ENV: (u32, &[u8], Range<u64>) = (1, b"uboot_env", 8128..8192);
const _: () = assert!(ENV.2.end - ENV.2.start == ENV_SECTORS as u64);

/// The loader's environment, all of p2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnvRegion(());

impl EnvRegion {
    pub fn start(&self) -> u64 { ENV.2.start }
    /// The one sector of it that is ever written.
    fn first(&self) -> Writable { Writable(ENV.2.start as u32) }
}

/// The sectors of a slot, first and last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    first: u64,
    last: u64,
}

/// Slot B, the stock system's. Its own type, so that no [`Region`] can lie in it.
struct StockSlot(Slot);

impl Slot {
    /// Slot A of a disk of `sectors`.
    pub fn find(dev: &mut impl LbaRead, sectors: u64) -> Result<Self, Fault> { Self::find_both(dev, sectors).map(|(slot, _)| slot) }

    /// The loader's environment on a disk of `sectors`: the second partition, with its name, at the one place
    /// this board has it. Everything that [`Slot::find`] checks must hold too, so nothing else lies there.
    pub fn find_uboot_env(dev: &mut impl LbaRead, sectors: u64) -> Result<EnvRegion, Fault> { Self::find_all(dev, sectors)?.2 }

    /// Both slots of a disk of `sectors`, if its table passes every one of the board's "Partition
    /// table checks".
    fn find_both(dev: &mut impl LbaRead, sectors: u64) -> Result<(Self, StockSlot), Fault> { Self::find_all(dev, sectors).map(|(slot, stock, _)| (slot, stock)) }

    /// Also the environment, without which the slots are still good.
    fn find_all(dev: &mut impl LbaRead, sectors: u64) -> Result<(Self, StockSlot, Result<EnvRegion, Fault>), Fault> {
        let mut used = [None; MOST_PARTITIONS];
        let (mut count, mut named, mut slots) = (0, 0, [None; 2]);
        let (mut environments, mut is_env) = (0, false);
        let mut sound = true;
        let table = gpt::verify_table(dev, &NsGeometry { lba_count: sectors, lba_shift: 9 }, &mut [0; 2 * SECTOR], |index, entry, name| {
            for (n, (at, guid, label)) in SLOTS.into_iter().enumerate() {
                let (is_guid, is_label) = (entry.unique_guid == guid, is_name(name, label));
                if !is_guid && !is_label { continue; }
                named += 1;
                sound &= is_guid && is_label && index == at && entry.last_lba.checked_sub(entry.first_lba) == Some(SLOT_SECTORS - 1);
                slots[n] = Some(Self { first: entry.first_lba, last: entry.last_lba });
            }
            let (at, label, place) = ENV;
            if is_name(name, label) {
                environments += 1;
                is_env = index == at && entry.first_lba == place.start && entry.last_lba == place.end - 1;
            }
            sound &= used.iter().flatten().all(|u: &gpt::GptEntry| u.unique_guid != entry.unique_guid
                && (entry.last_lba < u.first_lba || u.last_lba < entry.first_lba));
            match used.get_mut(count) {
                Some(free) => *free = Some(*entry),
                None => sound = false,
            }
            count += 1;
        }).map_err(Fault::Table)?;
        sound &= named == SLOTS.len() && table.alternate_lba == sectors - 1
            && table.first_usable >= 2 + ARRAY_SECTORS && table.last_usable.checked_add(1 + ARRAY_SECTORS).is_some_and(|l| l <= table.alternate_lba)
            && used.iter().flatten().all(|u| u.first_lba <= u.last_lba && u.first_lba >= table.first_usable && u.last_lba <= table.last_usable);
        let [Some(a), Some(b)] = slots else { return Err(Fault::Slots) };
        let env = if is_env && environments == 1 { Ok(EnvRegion(())) } else { Err(Fault::Env("no uboot_env at its place in p2")) };
        if sound { Ok((a, StockSlot(b), env)) } else { Err(Fault::Slots) }
    }
}

/// Whether the UTF-16LE `field`, up to its first zero, is `name`.
fn is_name(field: &[u8], name: &[u8]) -> bool {
    field.chunks_exact(2).map(|unit| le16(unit, 0)).take_while(|&unit| unit != 0).eq(name.iter().map(|&b| u16::from(b)))
}

/// Blocks of a file next to each other, by their number in the file and in the file system.
struct Extent {
    logical: u64,
    start: u64,
    blocks: u64,
}

struct Inode {
    size: u64,
    map: [u8; 60],
    /// The start of the checksums of its blocks, in a file system that has them.
    seed: Option<u32>,
    links: u16,
    flags: u32,
    /// The block with its extended attributes, or 0.
    attributes: u64,
}

impl Inode {
    /// A directory with an index over its names.
    fn is_indexed(&self) -> bool { self.flags & 0x1000 != 0 }

    /// The blocks of its extent tree outside the inode. Only of a tree that `extent` has walked.
    fn leaves(&self) -> impl Iterator<Item = u64> + '_ {
        let count = if le16(&self.map, 6) == 1 { usize::from(le16(&self.map, 2)) } else { 0 };
        self.map[12..].chunks_exact(12).take(count).map(leaf)
    }
}

/// The block an index entry of an extent tree names.
fn leaf(entry: &[u8]) -> u64 { u64::from(le32(entry, 4)) | u64::from(le16(entry, 8)) << 32 }

const ROOT: u32 = 2;
/// The inode that holds the blocks kept free for more group descriptors.
const RESIZE: u32 = 7;
const DIRECTORY: u16 = 0x4000;
const REGULAR: u16 = 0x8000;
const LINK: u16 = 0xa000;
/// The blocks of an inode are in an extent tree.
const EXTENTS: u32 = 0x8_0000;
const ENCRYPTED_OR_INLINE: u32 = 0x800 | 0x1000_0000;
const LARGEST_BLOCK: usize = 4096;
/// `/boot` holds a handful of files, `/lib/firmware` at most thousands. A longer search is a damaged directory.
const DIRECTORY_BLOCKS: u64 = 256;

/// Where a group descriptor names these blocks. The upper halves are 32 bytes further on.
const BLOCK_BITMAP: usize = 0;
const INODE_BITMAP: usize = 4;
const INODE_TABLE: usize = 8;

fn block_in(descriptor: &[u8; 64], field: usize) -> u64 { u64::from(le32(descriptor, field)) | u64::from(le32(descriptor, field + 32)) << 32 }

/// The ext4 file system in a slot. It is only read, and only as far as the way to some files.
struct Ext4<'a, D> {
    dev: &'a mut D,
    slot: Slot,
    block: u64,
    blocks: u64,
    /// The first block of group 0, the blocks in each group, and the number of groups.
    first_block: u64,
    group_blocks: u64,
    groups: u32,
    /// Only some groups start with a copy of the superblock.
    sparse: bool,
    /// The blocks of such a copy with the group descriptors after it, and the room for more of them.
    super_blocks: u64,
    /// The journal, the quotas and the list of orphans, 0 for none.
    system: [u32; 5],
    resizable: bool,
    inodes: u32,
    group_inodes: u32,
    inode_size: u64,
    descriptor: u64,
    /// The start of every checksum but the superblock's, with `metadata_csum`.
    seed: Option<u32>,
    /// The sector read last, and its number.
    sector: Sector,
    cached: Option<u64>,
}

impl<'a, D: LbaRead> Ext4<'a, D> {
    fn open(dev: &'a mut D, slot: Slot) -> Result<Self, Fault> {
        // File types, extents, 64 bits, flexible groups, large attributes, a checksum seed, large
        // directories, inline data and encryption, of which an inode says that it uses it. Not
        // here: a journal still to be replayed, and descriptors in other places.
        const INCOMPATIBLE: u32 = 0x2 | 0x40 | 0x80 | 0x200 | 0x400 | 0x2000 | 0x4000 | 0x8000 | 0x1_0000;
        const CHECKSUM_SEED: u32 = 0x2000;
        const CHECKSUMS: u32 = 0x400;
        const SPARSE: u32 = 0x1;
        /// Descriptor checksums of an older kind, which are not checked here.
        const OLD_CHECKSUMS: u32 = 0x10;
        const QUOTAS: u32 = 0x100;
        // Features that need no care, but tell where blocks of the file system are.
        const JOURNAL: u32 = 0x4;
        const RESIZABLE: u32 = 0x10;
        const CHOSEN_BACKUPS: u32 = 0x200;
        const ORPHAN_FILE: u32 = 0x1000;
        // What a writer must know of: sparse superblocks, large and huge files, descriptor
        // checksums, many links, extra inode fields, quotas, `CHECKSUMS` and projects. Not here:
        // clusters, a file system that is read-only, verified or shares blocks, and orphans still
        // to be cleaned up.
        const WRITABLE: u32 = SPARSE | 0x2 | 0x8 | OLD_CHECKSUMS | 0x20 | 0x40 | QUOTAS | CHECKSUMS | 0x2000;
        let mut fs = Self { dev, slot, block: 1024, blocks: 2, first_block: 0, group_blocks: 0, groups: 0, sparse: false, super_blocks: 0, system: [0; 5],
            resizable: false, inodes: 0, group_inodes: 0, inode_size: 0, descriptor: 32, seed: None, sector: [0; SECTOR], cached: None };
        let mut sb = [0; 1024];
        fs.read(1024, &mut sb)?;
        if le16(&sb, 56) != 0xef53 { return Err(Fault::Ext4("no superblock")); }
        let (compatible, incompatible, writable) = (le32(&sb, 92), le32(&sb, 96), le32(&sb, 100));
        if writable & CHECKSUMS != 0 {
            // The type of the checksums, of which there is one.
            if sb[373] != 1 || le32(&sb, 1020) != crc32c(!0, &sb[..1020]) { return Err(Fault::Ext4("superblock checksum")); }
            fs.seed = Some(if incompatible & CHECKSUM_SEED != 0 { le32(&sb, 624) } else { crc32c(!0, &sb[104..120]) });
        }
        // Clean and nothing else: no error, orphan recovery or replay noted, and no orphan listed.
        if le16(&sb, 58) != 1 || le32(&sb, 232) != 0 { return Err(Fault::Ext4("not cleanly unmounted")); }
        if incompatible & !INCOMPATIBLE != 0 || writable & !WRITABLE != 0 || writable & (OLD_CHECKSUMS | CHECKSUMS) == OLD_CHECKSUMS { return Err(Fault::Ext4("feature or unfinished journal")); }
        let wide = incompatible & 0x80 != 0;
        let shift = le32(&sb, 24);
        if shift > 2 { return Err(Fault::Ext4("block size")); }
        fs.block = 1024 << shift;
        fs.blocks = u64::from(le32(&sb, 4)) | if wide { u64::from(le32(&sb, 336)) << 32 } else { 0 };
        (fs.inodes, fs.group_inodes) = (le32(&sb, 0), le32(&sb, 40));
        fs.inode_size = if le32(&sb, 76) == 0 { 128 } else { u64::from(le16(&sb, 88)) };
        if wide { fs.descriptor = u64::from(le16(&sb, 254)); }
        (fs.first_block, fs.group_blocks) = (u64::from(le32(&sb, 20)), u64::from(le32(&sb, 32)));
        // One block of bitmap has a bit for each block or inode of a group.
        let bits = 8 * fs.block;
        let sound = fs.first_block == u64::from(fs.block == 1024) && (fs.first_block + 1..=(slot.last - slot.first + 1) * SECTOR as u64 / fs.block).contains(&fs.blocks)
            && (8..=bits).contains(&fs.group_blocks) && fs.group_blocks % 8 == 0 && (8..=bits).contains(&u64::from(fs.group_inodes)) && fs.group_inodes % 8 == 0
            && fs.inode_size.is_power_of_two() && (128..=fs.block).contains(&fs.inode_size)
            && fs.descriptor.is_power_of_two() && (if wide { 64 } else { 32 }..=1024).contains(&fs.descriptor);
        if !sound { return Err(Fault::Ext4("superblock")); }
        let groups = (fs.blocks - fs.first_block).div_ceil(fs.group_blocks);
        if groups * u64::from(fs.group_inodes) != u64::from(fs.inodes) { return Err(Fault::Ext4("superblock")); }
        // No more than there are inodes.
        fs.groups = groups as u32;
        // With two copies in chosen groups, every group counts as one that has them.
        fs.sparse = writable & SPARSE != 0 && compatible & CHOSEN_BACKUPS == 0;
        fs.super_blocks = 1 + (groups * fs.descriptor).div_ceil(fs.block) + u64::from(le16(&sb, 206));
        fs.resizable = compatible & RESIZABLE != 0;
        // A journal on another disk has no inode here, and is refused.
        if compatible & JOURNAL != 0 {
            fs.system[0] = le32(&sb, 224);
            if fs.system[0] == 0 { return Err(Fault::Ext4("journal elsewhere")); }
        }
        if writable & QUOTAS != 0 { fs.system[1..4].copy_from_slice(&[le32(&sb, 576), le32(&sb, 580), le32(&sb, 620)]); }
        if compatible & ORPHAN_FILE != 0 { fs.system[4] = le32(&sb, 640); }
        Ok(fs)
    }

    /// Reads bytes of the partition, never outside it.
    fn read(&mut self, at: u64, to: &mut [u8]) -> Result<(), Fault> {
        let (mut at, mut done) = (at, 0);
        while done < to.len() {
            let lba = self.slot.first.checked_add(at / SECTOR as u64).filter(|&l| l <= self.slot.last).ok_or(Fault::Ext4("block outside the slot"))?;
            if self.cached != Some(lba) {
                self.cached = None;
                self.dev.read(lba, &mut self.sector).map_err(|_| Fault::Ext4("read"))?;
                self.cached = Some(lba);
            }
            let within = (at % SECTOR as u64) as usize;
            let n = (SECTOR - within).min(to.len() - done);
            to[done..done + n].copy_from_slice(&self.sector[within..within + n]);
            (at, done) = (at + n as u64, done + n);
        }
        Ok(())
    }

    /// Continues the checksum `state` over bytes of the partition.
    fn checksum(&mut self, mut state: u32, mut at: u64, mut len: u64) -> Result<u32, Fault> {
        let mut buf = [0; SECTOR];
        while len != 0 {
            // To the next sector's start, so that each is read once.
            let n = (SECTOR as u64 - at % SECTOR as u64).min(len);
            self.read(at, &mut buf[..n as usize])?;
            state = crc32c(state, &buf[..n as usize]);
            (at, len) = (at + n, len - n);
        }
        Ok(state)
    }

    /// Where a block starts in the partition.
    fn at(&self, block: u64) -> Result<u64, Fault> {
        if (1..self.blocks).contains(&block) { Ok(block * self.block) } else { Err(Fault::Ext4("block number")) }
    }

    /// The first 64 bytes of a group's descriptor, zeros after a shorter one.
    fn group(&mut self, group: u32) -> Result<[u8; 64], Fault> {
        // After the superblock's block.
        let descriptors = (self.first_block + 1) * self.block;
        let mut descriptor = [0; 64];
        let (at, len) = (descriptors + u64::from(group) * self.descriptor, self.descriptor.min(64) as usize);
        self.read(at, &mut descriptor[..len])?;
        if let Some(seed) = self.seed {
            // Each checksum counts itself as 0.
            let sum = crc32c(crc32c(crc32c(seed, &group.to_le_bytes()), &descriptor[..30]), &[0; 2]);
            let sum = self.checksum(sum, at + 32, self.descriptor - 32)?;
            if sum as u16 != le16(&descriptor, 30) { return Err(Fault::Ext4("group checksum")); }
        }
        Ok(descriptor)
    }

    /// Whether all of `range` is marked as used in the bitmap that `field` names. The bitmap has a bit
    /// for each of the group's `count` blocks or inodes.
    fn is_used(&mut self, descriptor: &[u8; 64], field: usize, count: u64, mut range: Range<u64>) -> Result<bool, Fault> {
        let mut buf = [0; LARGEST_BLOCK];
        let bitmap = &mut buf[..count as usize / 8];
        self.read(self.at(block_in(descriptor, field))?, bitmap)?;
        if let Some(seed) = self.seed {
            // The checksums are in the order of the bitmaps, with 16 bits here and 16 further on.
            let at = 24 + field / 2;
            let mask = if self.descriptor < 64 { 0xffff } else { !0 };
            let stored = u32::from(le16(descriptor, at)) | u32::from(le16(descriptor, at + 32)) << 16;
            if crc32c(seed, bitmap) & mask != stored {
                return Err(Fault::Ext4(if field == BLOCK_BITMAP { "block bitmap checksum" } else { "inode bitmap checksum" }));
            }
        }
        Ok(range.all(|n| bitmap[n as usize / 8] >> (n % 8) & 1 != 0))
    }

    /// The first 128 bytes of an inode that is in use and holds no extended attribute of others, and
    /// the start of the checksums of its blocks.
    fn raw_inode(&mut self, number: u32) -> Result<([u8; 128], Option<u32>), Fault> {
        const NO_INODES: u16 = 1;
        const ATTRIBUTE: u32 = 0x20_0000;
        let index = number.checked_sub(1).filter(|_| number <= self.inodes).ok_or(Fault::Ext4("inode number"))?;
        let descriptor = self.group(index / self.group_inodes)?;
        let bit = u64::from(index % self.group_inodes);
        if le16(&descriptor, 18) & NO_INODES != 0 || !self.is_used(&descriptor, INODE_BITMAP, u64::from(self.group_inodes), bit..bit + 1)? {
            return Err(Fault::Ext4("free inode"));
        }
        let table = self.at(block_in(&descriptor, INODE_TABLE))?;
        let at = table + bit * self.inode_size;
        let mut raw = [0; 128];
        self.read(at, &mut raw)?;
        let seed = self.seed.map(|seed| crc32c(crc32c(seed, &number.to_le_bytes()), &raw[100..104]));
        if let Some(seed) = seed {
            let mut sum = crc32c(crc32c(crc32c(seed, &raw[..124]), &[0; 2]), &raw[126..]);
            let (mut stored, mut mask) = (u32::from(le16(&raw, 124)), 0xffff);
            if self.inode_size > 128 {
                // How many more fields there are. With 4 bytes of them comes the upper half.
                let mut extra = [0; 4];
                self.read(at + 128, &mut extra)?;
                if le16(&extra, 0) >= 4 {
                    (stored, mask) = (stored | u32::from(le16(&extra, 2)) << 16, !0);
                    extra[2..].fill(0);
                }
                sum = self.checksum(crc32c(sum, &extra), at + 132, self.inode_size - 132)?;
            }
            if sum & mask != stored { return Err(Fault::Ext4("inode checksum")); }
        }
        // No directory names such an inode, and it is none of the file system's own.
        if le32(&raw, 32) & ATTRIBUTE != 0 { return Err(Fault::Ext4("inode of an attribute")); }
        Ok((raw, seed))
    }

    fn inode(&mut self, number: u32, kind: u16) -> Result<Inode, Fault> {
        let (raw, seed) = self.raw_inode(number)?;
        let (mode, links, flags) = (le16(&raw, 0), le16(&raw, 26), le32(&raw, 32));
        if mode & 0xf000 != kind || links == 0 { return Err(Fault::Ext4("inode kind")); }
        if flags & EXTENTS == 0 || flags & ENCRYPTED_OR_INLINE != 0 { return Err(Fault::Ext4("inode without plain extents")); }
        let mut map = [0; 60];
        map.copy_from_slice(&raw[40..100]);
        Ok(Inode { size: u64::from(le32(&raw, 4)) | u64::from(le32(&raw, 108)) << 32, map, seed, links, flags,
            attributes: u64::from(le32(&raw, 104)) | u64::from(le16(&raw, 118)) << 32 })
    }

    /// A directory on the way to a file that will be written. The blocks of an index over the names have
    /// checksums of their own, which are not checked here. Directories of one block have none.
    fn plain_directory(&mut self, number: u32) -> Result<Inode, Fault> {
        let directory = self.inode(number, DIRECTORY)?;
        if directory.is_indexed() { Err(Fault::Ext4("indexed directory")) } else { Ok(directory) }
    }

    /// The target of a symbolic link and its length, `None` for an inode that is none. A target too long
    /// for the inode gets the length 0, which no real one has.
    fn link(&mut self, number: u32) -> Result<Option<([u8; 60], usize)>, Fault> {
        let (raw, _) = self.raw_inode(number)?;
        if le16(&raw, 0) & 0xf000 != LINK { return Ok(None); }
        if le16(&raw, 26) == 0 { return Err(Fault::Ext4("deleted link")); }
        let mut target = [0; 60];
        target.copy_from_slice(&raw[40..100]);
        // A short one is in the place of the extent tree, with a zero after it.
        let len = le32(&raw, 4) as usize;
        let is_short = le32(&raw, 32) & (EXTENTS | ENCRYPTED_OR_INLINE) == 0 && le32(&raw, 108) == 0 && len < target.len();
        Ok(Some((target, if is_short { len } else { 0 })))
    }

    /// Whether inode `number` is a symbolic link to `/usr/lib`. Any other link is refused.
    fn is_link_to_usr_lib(&mut self, number: u32) -> Result<bool, Fault> {
        let Some((target, len)) = self.link(number)? else { return Ok(false) };
        if matches!(&target[..len], b"usr/lib" | b"/usr/lib") { Ok(true) } else { Err(Fault::Ext4("link at /lib")) }
    }

    /// Checks that a file's extents hold all of it, in order, without a hole.
    fn check_whole(&mut self, file: &Inode) -> Result<(), Fault> {
        let (mut nth, mut next) = (0, 0);
        while let Some(extent) = self.extent(file, nth)? {
            if extent.logical != next { return Err(Fault::Ext4("file with a hole")); }
            (nth, next) = (nth + 1, next + extent.blocks);
        }
        if next == file.size.div_ceil(self.block) { Ok(()) } else { Err(Fault::Ext4("file size")) }
    }

    /// Whether a group starts with a copy of the superblock and the descriptors: 0, 1 and the
    /// powers of 3, 5 and 7, or all.
    fn has_superblock(&self, group: u32) -> bool {
        !self.sparse || group <= 1 || [3, 5, 7].into_iter().any(|base| core::iter::successors(Some(base), |n| u32::checked_mul(*n, base)).find(|&n| n >= group) == Some(group))
    }

    /// Finds `/boot/<name>`, a file that may be written over: it has one name, all of it is in one piece that
    /// has been written before, and no part of that is free or the file system's own. Returns its first sector
    /// on the disk and its sectors.
    fn plain_file(&mut self, name: &[u8]) -> Result<(u64, u64), Fault> {
        const APPEND_ONLY: u32 = 0x20;
        const IMMUTABLE_OR_VERITY: u32 = 0x10 | 0x10_0000;
        let root = self.plain_directory(ROOT)?;
        let boot = self.lookup(&root, b"boot")?;
        let boot = self.plain_directory(boot)?;
        let file = self.lookup(&boot, name)?;
        let file = self.inode(file, REGULAR)?;
        // Nothing keeps it from being written over.
        if file.links != 1 || file.flags & (APPEND_ONLY | IMMUTABLE_OR_VERITY) != 0 { return Err(Fault::Ext4("file linked or protected")); }
        let extent = self.extent(&file, 0)?.ok_or(Fault::Ext4("empty file"))?;
        if self.extent(&file, 1)?.is_some() || extent.logical != 0 || file.size.div_ceil(self.block) != extent.blocks {
            return Err(Fault::Ext4("file in pieces"));
        }
        self.check_data(&(extent.start..extent.start + extent.blocks), &file, [&root, &boot])?;
        if file.size % SECTOR as u64 != 0 { return Err(Fault::Ext4("file size")); }
        let start = self.slot.first + extent.start * (self.block / SECTOR as u64);
        let count = file.size / SECTOR as u64;
        // (`open` and `extent` bound every block by the slot)
        if start + count > self.slot.last + 1 { return Err(Fault::Ext4("block outside the slot")); }
        Ok((start, count))
    }

    /// Refuses the blocks `log` of `file` unless each of them is allocated and none holds anything of
    /// the file system itself: superblocks, descriptors, the bitmaps and inode tables of every group,
    /// which may lie in any other, its journal and other files of its own, and what has just been read
    /// on the way to `file`.
    fn check_data(&mut self, log: &Range<u64>, file: &Inode, directories: [&Inode; 2]) -> Result<(), Fault> {
        const NO_BITMAP: u16 = 2;
        let apart = |first: u64, blocks: u64| if first >= log.end || first + blocks <= log.start { Ok(()) } else { Err(Fault::Ext4("file over metadata")) };
        let table_blocks = (u64::from(self.group_inodes) * self.inode_size).div_ceil(self.block);
        for group in 0..self.groups {
            let descriptor = self.group(group)?;
            let start = self.first_block + u64::from(group) * self.group_blocks;
            if self.has_superblock(group) { apart(start, self.super_blocks)?; }
            for (field, blocks) in [(BLOCK_BITMAP, 1), (INODE_BITMAP, 1), (INODE_TABLE, table_blocks)] {
                let first = block_in(&descriptor, field);
                self.at(first)?;
                self.at(first + blocks - 1)?;
                apart(first, blocks)?;
            }
            let here = log.start.max(start)..log.end.min(start + self.group_blocks);
            if here.is_empty() { continue; }
            if le16(&descriptor, 18) & NO_BITMAP != 0 { return Err(Fault::Ext4("no block bitmap")); }
            if !self.is_used(&descriptor, BLOCK_BITMAP, self.group_blocks, here.start - start..here.end - start)? { return Err(Fault::Ext4("file in free blocks")); }
        }
        if self.resizable {
            // Its one block outside the copies of the superblock: the list of the others.
            apart(u64::from(le32(&self.raw_inode(RESIZE)?.0, 92)), 1)?;
        }
        for number in self.system {
            if number == 0 { continue; }
            let inode = self.inode(number, REGULAR)?;
            self.check_apart(&inode, &apart)?;
        }
        for directory in directories { self.check_apart(directory, &apart)?; }
        // A file's own blocks are `log`, the rest of it is not.
        for block in file.leaves().chain([file.attributes]) { apart(block, 1)?; }
        Ok(())
    }

    /// Checks every block of a file with `apart`.
    fn check_apart(&mut self, inode: &Inode, apart: &impl Fn(u64, u64) -> Result<(), Fault>) -> Result<(), Fault> {
        let mut nth = 0;
        while let Some(extent) = self.extent(inode, nth)? {
            apart(extent.start, extent.blocks)?;
            nth += 1;
        }
        for block in inode.leaves().chain([inode.attributes]) { apart(block, 1)?; }
        Ok(())
    }

    /// The `nth` extent of a file whose tree has at most one level below the inode.
    fn extent(&mut self, inode: &Inode, mut nth: u64) -> Result<Option<Extent>, Fault> {
        const NODE: Fault = Fault::Ext4("extent tree");
        /// The entries and the depth of a node of `len` bytes.
        fn node(head: &[u8], len: u64) -> Result<(u64, u16), Fault> {
            let (count, room) = (u64::from(le16(head, 2)), u64::from(le16(head, 4)));
            if le16(head, 0) == 0xf30a && count <= room && 12 + room * 12 <= len { Ok((count, le16(head, 6))) } else { Err(NODE) }
        }
        let (count, depth) = node(&inode.map, inode.map.len() as u64)?;
        let entry = |n: u64| &inode.map[12 + n as usize * 12..][..12];
        // The first block that is not below entry `n` of the inode, but below the next one.
        let end = |n: u64| if n + 1 < count { u64::from(le32(entry(n + 1), 0)) } else { 1 << 32 };
        let mut raw = [0; 12];
        let mut covers = 0..1 << 32;
        match depth {
            0 if nth >= count => return Ok(None),
            0 => raw.copy_from_slice(entry(nth)),
            1 => {
                if (0..count).any(|n| u64::from(le32(entry(n), 0)) >= end(n)) { return Err(NODE); }
                let mut leaves = 0..count;
                loop {
                    let Some(n) = leaves.next() else { return Ok(None) };
                    let leaf = self.at(leaf(entry(n)))?;
                    self.read(leaf, &mut raw)?;
                    let (count, depth) = node(&raw, self.block)?;
                    if depth != 0 || count == 0 { return Err(NODE); }
                    if let Some(seed) = inode.seed {
                        let len = 12 + u64::from(le16(&raw, 4)) * 12;
                        let mut stored = [0; 4];
                        if len + 4 > self.block { return Err(NODE); }
                        self.read(leaf + len, &mut stored)?;
                        if self.checksum(seed, leaf, len)? != le32(&stored, 0) { return Err(Fault::Ext4("extent checksum")); }
                    }
                    if nth < count {
                        self.read(leaf + 12 + nth * 12, &mut raw)?;
                        covers = u64::from(le32(entry(n), 0))..end(n);
                        break;
                    }
                    nth -= count;
                }
            }
            _ => return Err(NODE),
        }
        let extent = Extent {
            logical: u64::from(le32(&raw, 0)),
            start: u64::from(le32(&raw, 8)) | u64::from(le16(&raw, 6)) << 32,
            blocks: u64::from(le16(&raw, 4)),
        };
        // A longer one is allocated but was never written.
        if !(1..=0x8000).contains(&extent.blocks) { return Err(Fault::Ext4("unwritten extent")); }
        if extent.logical < covers.start || extent.logical + extent.blocks > covers.end { return Err(NODE); }
        self.at(extent.start)?;
        self.at(extent.start + extent.blocks - 1)?;
        Ok(Some(extent))
    }

    /// Checks the end of a directory's block, which holds the checksum of its names.
    fn check_names(directory: &Inode, block: &[u8]) -> Result<(), Fault> {
        let Some(seed) = directory.seed else { return Ok(()) };
        let (names, tail) = block.split_at(block.len() - 12);
        let sound = le32(tail, 0) == 0 && le32(tail, 4) == 0xde00_000c && crc32c(seed, names) == le32(tail, 8);
        if sound { Ok(()) } else { Err(Fault::Ext4("directory checksum")) }
    }

    /// The inode number of `name`, which must be in a directory once.
    fn lookup(&mut self, directory: &Inode, name: &[u8]) -> Result<u32, Fault> {
        let [found] = self.find(directory, [name])?;
        found.ok_or(Fault::Ext4("no such file in /boot"))
    }

    /// The inode numbers of `names`, each of which may be in a directory once.
    fn find<const N: usize>(&mut self, directory: &Inode, names: [&[u8]; N]) -> Result<[Option<u32>; N], Fault> {
        const ENTRY: Fault = Fault::Ext4("directory entry");
        const SIZE: Fault = Fault::Ext4("directory size");
        // Whole blocks, so that no entry can lie past the directory's end.
        let blocks = directory.size / self.block;
        if directory.size % self.block != 0 || blocks > DIRECTORY_BLOCKS { return Err(SIZE); }
        let mut buf = [0; LARGEST_BLOCK];
        let block = &mut buf[..self.block as usize];
        let (mut nth, mut next, mut found) = (0, 0, [None; N]);
        while let Some(extent) = self.extent(directory, nth)? {
            nth += 1;
            if extent.logical != next || next + extent.blocks > blocks { return Err(SIZE); }
            next += extent.blocks;
            for n in 0..extent.blocks {
                let at = self.at(extent.start + n)?;
                self.read(at, block)?;
                // The index's own blocks hold no names: the first, and those that look like one unused
                // entry over the whole block, its checksum included.
                let is_index = extent.logical + n == 0 || le32(block, 0) == 0 && usize::from(le16(block, 4)) == block.len();
                if directory.is_indexed() && is_index { continue; }
                Self::check_names(directory, block)?;
                let mut rest = &block[..];
                while !rest.is_empty() {
                    if rest.len() < 8 { return Err(ENTRY); }
                    let (len, name_len) = (usize::from(le16(rest, 4)), usize::from(rest[6]));
                    if len < 8 || len % 4 != 0 || len > rest.len() || 8 + name_len > len { return Err(ENTRY); }
                    let number = le32(rest, 0);
                    for (name, found) in names.iter().zip(&mut found) {
                        if number != 0 && &rest[8..8 + name_len] == *name && found.replace(number).is_some() { return Err(ENTRY); }
                    }
                    rest = &rest[len..];
                }
            }
        }
        if next != blocks { return Err(SIZE); }
        Ok(found)
    }
}

impl<D: LbaRead> Ext4<'_, D> {
    /// The inode of `path`, which starts in directory `from`. It may lead over `links` more symbolic links
    /// with a target below the link's own directory: nothing goes up, or back to the root.
    fn walk(&mut self, from: u32, path: &[u8], links: &mut u32) -> Result<u32, Fault> {
        let mut at = from;
        for name in path.split(|&b| b == b'/') {
            if matches!(name, b"" | b"." | b"..") { return Err(Fault::Ext4("path or link target")); }
            let directory = self.inode(at, DIRECTORY)?;
            let [found] = self.find(&directory, [name])?;
            let found = found.ok_or(Fault::Ext4("no such file"))?;
            at = match self.link(found)? {
                None => found,
                Some((target, len)) => {
                    *links = links.checked_sub(1).ok_or(Fault::Ext4("too many links"))?;
                    self.walk(at, &target[..len], links)?
                }
            };
        }
        Ok(at)
    }

    /// Reads all of a file to the front of `to` and returns its size.
    fn read_file(&mut self, file: &Inode, to: &mut [u8]) -> Result<usize, Fault> {
        let to = usize::try_from(file.size).ok().and_then(|size| to.get_mut(..size)).ok_or(Fault::Ext4("file larger than its buffer"))?;
        self.check_whole(file)?;
        let (mut nth, mut done) = (0, 0);
        while done < to.len() {
            let extent = self.extent(file, nth)?.ok_or(Fault::Ext4("file size"))?;
            let len = (to.len() - done).min((extent.blocks * self.block) as usize);
            let at = self.at(extent.start)?;
            self.read(at, &mut to[done..done + len])?;
            (nth, done) = (nth + 1, done + len);
        }
        Ok(done)
    }
}

/// The size in bytes of each of some files, `None` for one that is missing.
pub type Sizes<const N: usize> = [Option<u64>; N];

/// Looks for `files`, names with the sizes they should have, in `/lib/firmware` of the stock system in
/// slot B. A file of the right size must also have all its blocks in place. Nothing is written, no
/// journal is replayed, and a file system that would need one is refused. Only with an armed watchdog,
/// as for the log, and only while nobody else uses the card.
pub fn stock_files<M: MmioSpace, const N: usize>(io: M, _: Armed, files: [(&str, u64); N]) -> Result<Sizes<N>, Fault> {
    in_slots(io, LOOK_US, |card, _, stock| sizes_in(card, stock, files))
}

/// Reads the whole file at `path`, from the root of slot B on, to the front of `to` and returns its size.
/// The same rules as for [`stock_files`]. The way there may lead over two symbolic links that are relative
/// and do not go up. A file system has no checksum of a file's content: the caller has to check it.
pub fn stock_read_file<M: MmioSpace>(io: M, _: Armed, path: &str, to: &mut [u8]) -> Result<usize, Fault> {
    in_slots(io, READ_US, |card, _, StockSlot(slot)| file_in(card, slot, path, to))
}

/// The same for a file of slot A, this kernel's own. It is only read too.
pub fn slot_a_read_file<M: MmioSpace>(io: M, _: Armed, path: &str, to: &mut [u8]) -> Result<usize, Fault> {
    in_slots(io, READ_US, |card, slot, _| file_in(card, slot, path, to))
}

/// For one file: 2 s with the last command.
const READ_US: u64 = 2_000_000 - COMMAND_US;

fn file_in(dev: &mut impl LbaRead, slot: Slot, path: &str, to: &mut [u8]) -> Result<usize, Fault> {
    // This also ends a link that goes round in a circle.
    const MOST_LINKS: u32 = 2;
    let mut fs = Ext4::open(dev, slot)?;
    let number = fs.walk(ROOT, path.strip_prefix('/').unwrap_or(path).as_bytes(), &mut { MOST_LINKS })?;
    let file = fs.inode(number, REGULAR)?;
    fs.read_file(&file, to)
}

/// Runs `look` over the card for up to `within_us`, once its partition table has shown where the slots are.
fn in_slots<M: MmioSpace, T>(io: M, within_us: u64, look: impl FnOnce(&mut Card<M>, Slot, StockSlot) -> Result<T, Fault>) -> Result<T, Fault> {
    let mut card = Card::open(io, within_us, false)?;
    let sectors = card.sectors;
    let found = Slot::find_both(&mut card, sectors).and_then(|(slot, stock)| look(&mut card, slot, stock));
    found.map_err(|e| {
        let Some(unread) = card.unread else { return e };
        // The card may still be sending the sector, and the log's next write needs it ready.
        card.leave_ready();
        unread
    })
}

fn sizes_in<const N: usize>(dev: &mut impl LbaRead, StockSlot(slot): StockSlot, files: [(&str, u64); N]) -> Result<Sizes<N>, Fault> {
    const MISSING: Fault = Fault::Ext4("no /lib/firmware");
    let mut fs = Ext4::open(dev, slot)?;
    let root = fs.inode(ROOT, DIRECTORY)?;
    let [lib, usr] = fs.find(&root, [b"lib", b"usr"])?;
    let mut lib = lib.ok_or(MISSING)?;
    if fs.is_link_to_usr_lib(lib)? {
        let usr = fs.inode(usr.ok_or(MISSING)?, DIRECTORY)?;
        let [found] = fs.find(&usr, [b"lib"])?;
        lib = found.ok_or(MISSING)?;
    }
    let lib = fs.inode(lib, DIRECTORY)?;
    let [firmware] = fs.find(&lib, [b"firmware"])?;
    let firmware = fs.inode(firmware.ok_or(MISSING)?, DIRECTORY)?;
    let numbers = fs.find(&firmware, files.map(|(name, _)| name.as_bytes()))?;
    let mut sizes = [None; N];
    for ((number, (_, expected)), size) in numbers.into_iter().zip(files).zip(&mut sizes) {
        let Some(number) = number else { continue };
        let file = fs.inode(number, REGULAR)?;
        if file.size == expected { fs.check_whole(&file)?; }
        *size = Some(file.size);
    }
    Ok(sizes)
}

/// The log file's marks, all numbers little-endian. At the start of its first sector:
/// `MKPLOG01`, that sector's own LBA (u64), the file's sectors (u32) and the CRC-32 of those 20
/// bytes. In the last 32 bytes of its last sector: `MKPLOGEND1`, six zeros, the first sector's LBA
/// (u64) and eight zeros. Neither sector is ever written here.
pub const HEAD_MAGIC: [u8; 8] = *b"MKPLOG01";
pub const TAIL_MAGIC: [u8; 10] = *b"MKPLOGEND1";
pub const TAIL: usize = 32;
const HEAD: usize = 24;

/// Each sector between them is all zero or a record: `MKPR`, then as u32 its generation, the boot's
/// number, where its text starts in what that boot logged, its length in 16 bits and the reason of
/// the flush in 16, the milliseconds since the kernel's start, the timer ticks, and the CRC-32 of
/// the sector with 0 in this field. The text follows. Generation g is in sector 1 + g modulo the
/// number of records.
const RECORD_MAGIC: [u8; 4] = *b"MKPR";
const RECORD_CRC: usize = 28;
pub const RECORD_HEADER: usize = 32;
pub const RECORD_TEXT: usize = SECTOR - RECORD_HEADER;

pub const MOST_SECTORS: u32 = 256;
/// Text waiting for a flush. More than all records of the largest file hold.
const TEXT: usize = MOST_SECTORS as usize * SECTOR;

fn head_mark(start: u64, count: u32) -> [u8; HEAD] {
    let mut mark = [0; HEAD];
    mark[..8].copy_from_slice(&HEAD_MAGIC);
    mark[8..16].copy_from_slice(&start.to_le_bytes());
    mark[16..20].copy_from_slice(&count.to_le_bytes());
    let crc = crc32_ieee(&mark[..20]);
    mark[20..].copy_from_slice(&crc.to_le_bytes());
    mark
}

fn tail_mark(start: u64) -> [u8; TAIL] {
    let mut mark = [0; TAIL];
    mark[..TAIL_MAGIC.len()].copy_from_slice(&TAIL_MAGIC);
    mark[16..24].copy_from_slice(&start.to_le_bytes());
    mark
}

/// Sectors inside slot A that both marks prove to be the log file and nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    slot: Slot,
    start: u64,
    count: u32,
}

impl Region {
    fn new(slot: Slot, start: u64, count: u32) -> Option<Self> {
        let last = start.checked_add(u64::from(count).checked_sub(1)?)?;
        ((3..=MOST_SECTORS).contains(&count) && start >= slot.first && last <= slot.last).then_some(Self { slot, start, count })
    }

    pub fn start(&self) -> u64 { self.start }
    pub fn count(&self) -> u32 { self.count }

    /// How many sectors there are between the marks.
    fn records(&self) -> u32 { self.count.saturating_sub(2) }

    /// The sector of the record with this generation. Never one with a mark.
    fn record(&self, generation: u32) -> Option<u64> {
        let index = 1 + generation.checked_rem(self.records())?;
        let lba = self.start.checked_add(u64::from(index))?;
        (index + 1 < self.count && (self.slot.first..=self.slot.last).contains(&lba)).then_some(lba)
    }

    fn writable(&self, generation: u32) -> Result<Writable, Fault> {
        self.record(generation).and_then(|lba| u32::try_from(lba).ok()).map(Writable).ok_or(Fault::Mark("sector outside the file"))
    }

    /// The generation and the boot of the newest whole record, zeros without one. A record with a
    /// wrong CRC was cut short. A sector that is neither empty nor a record, or a whole record that
    /// this log never writes there, means that something else has written to the file.
    fn newest(&self, dev: &mut impl LbaRead) -> Result<(u32, u32), Fault> {
        let mut newest = (0, 0);
        let mut sector = [0; SECTOR];
        for lba in self.start + 1..=self.start + u64::from(self.records()) {
            dev.read(lba, &mut sector).map_err(|_| Fault::Mark("read"))?;
            if sector == [0; SECTOR] { continue; }
            if sector[..4] != RECORD_MAGIC { return Err(Fault::Mark("record")); }
            let (generation, boot, crc) = (le32(&sector, 4), le32(&sector, 8), le32(&sector, RECORD_CRC));
            let (len, reason) = (usize::from(le16(&sector, 16)), le16(&sector, 18));
            sector[RECORD_CRC..RECORD_HEADER].fill(0);
            if crc != crc32_ieee(&sector) { continue; }
            // Each boot in the file has written a generation at least. Only a last flush writes a
            // record without text.
            let possible = (1..=generation).contains(&boot) && self.record(generation) == Some(lba) && len <= RECORD_TEXT
                && (Reason::Early as u16..=Reason::TrialEnd as u16).contains(&reason) && (len != 0 || reason >= Reason::Fatal as u16);
            if !possible { return Err(Fault::Mark("impossible record")); }
            if generation > newest.0 { newest = (generation, boot); }
        }
        // As many sectors again can be written before the number runs out.
        if newest.0 > u32::MAX / 2 { Err(Fault::Mark("generation")) } else { Ok(newest) }
    }

    /// Finds the file and checks its marks.
    pub fn find(dev: &mut impl LbaRead, slot: Slot) -> Result<Self, Fault> {
        let (start, count) = Ext4::open(dev, slot)?.plain_file(b"makepados.log")?;
        let region = u32::try_from(count).ok().and_then(|count| Self::new(slot, start, count)).ok_or(Fault::Ext4("log file size"))?;
        let mut sector = [0; SECTOR];
        dev.read(region.start + u64::from(region.count) - 1, &mut sector).map_err(|_| Fault::Mark("read"))?;
        if sector[SECTOR - TAIL..] != tail_mark(region.start) { return Err(Fault::Mark("tail")); }
        dev.read(region.start, &mut sector).map_err(|_| Fault::Mark("read"))?;
        if sector[..HEAD] != head_mark(region.start, region.count) { return Err(Fault::Mark("head")); }
        Ok(region)
    }
}

// ---- The image and the loader's counter ----

/// The sectors of `/boot/Image-makepados` and nothing else. The stock system has made it beforehand, as large
/// as an image may ever be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageFile {
    start: u64,
}

impl ImageFile {
    pub const SECTORS: u32 = (MAX_TRANSFER_BYTES / SECTOR) as u32;

    pub fn find(dev: &mut impl LbaRead, slot: Slot) -> Result<Self, Fault> {
        let (start, count) = Ext4::open(dev, slot)?.plain_file(b"Image-makepados")?;
        // Every sector has a number that a command can carry.
        if count != u64::from(Self::SECTORS) || u32::try_from(start + count).is_err() { return Err(Fault::Ext4("image file is not 4 MiB")); }
        Ok(Self { start })
    }

    pub fn start(&self) -> u64 { self.start }

    fn writable(&self, n: u32) -> Option<Writable> { (n < Self::SECTORS).then(|| Writable((self.start + u64::from(n)) as u32)) }
}

/// Sector `n` of a file that holds `image` and then zeros.
fn padded(image: &[u8], n: u32) -> Sector {
    let mut sector = [0; SECTOR];
    let rest = image.get(n as usize * SECTOR..).unwrap_or(&[]);
    let len = rest.len().min(SECTOR);
    sector[..len].copy_from_slice(&rest[..len]);
    sector
}

/// Reads the whole environment and checks that either value of the counter is one write of its first sector
/// away, with slot B as a way back. Leaves `env` as it is on the card.
fn read_env(card: &mut Card<impl MmioSpace>, region: EnvRegion, env: &mut [u8; ENV_BYTES]) -> Result<u8, Fault> {
    LbaRead::read(card, region.start(), env).map_err(|_| Fault::Env("read"))?;
    let left = match UbootEnv::validate(env).map_err(Fault::EnvEdit)? {
        BootState { boot_a_left: Some(left @ 0..=1), .. } => left as u8,
        _ => return Err(Fault::Env("BOOT_A_LEFT is neither 0 nor 1")),
    };
    // There and back.
    for left in [left ^ 1, left] {
        if UbootEnv::set_boot_a_left(env, left).map_err(Fault::EnvEdit)?.mask != 1 { return Err(Fault::Env("BOOT_A_LEFT is not in the first sector")); }
    }
    Ok(left)
}

/// The card, for the log's flushes and for work that is no part of the log. It has the card for one short turn
/// after another. The log's lock is held only between two uses of the card, so the console never waits for one.
pub struct Access<'a, M, F, U, C = fn() -> Option<()>> {
    pub io: M,
    pub latch: &'a Latch,
    /// Waits for the card, which is the caller's for as long as it keeps the answer. None if the kernel stops.
    pub claim: C,
    /// Waits for the log. Nobody sleeps with it.
    pub log: F,
    /// When a reset may come, on `io`'s clock.
    pub until_us: U,
}

/// A turn ends after this many sectors, or after this long.
const TURN_SECTORS: u32 = 64;
const TURN_US: u64 = 250_000;

impl<M, L, F, U, T, C> Access<'_, M, F, U, C>
where M: MmioSpace + Copy, L: DerefMut<Target = EmmcLog<M>>, F: FnMut() -> L, U: Fn() -> u64, C: FnMut() -> Option<T> {
    /// [`EmmcLog::flush`] for a kernel that runs: text comes into the log meanwhile, and waits for the next one.
    pub fn flush(&mut self, reason: Reason, ticks: u32) -> Result<(), Fault> {
        let Some(_turn) = (self.claim)() else { return Ok(()) };
        let (began, until_us) = (self.io.now_us(), (self.until_us)());
        let mut end = None;
        loop {
            let (mut card, place, sector, generation, done) = {
                let mut log = (self.log)();
                let EmmcLog { open: Some(open), text, .. } = &mut *log else { return Ok(()) };
                let end = *end.get_or_insert(open.logged);
                if open.done >= end || self.latch.get().is_some() { return Ok(()); }
                open.card.until = until_us;
                let now = self.io.now_us();
                let (sector, done) = open.record(text, open.generation, open.done..end, reason, ticks, now);
                match flush_has_time(began, now, until_us).and_then(|()| open.region.writable(open.generation)) {
                    Ok(place) => (open.card.clone(), place, sector, open.generation, done),
                    Err(e) => return log.end(Err(e), self.latch),
                }
            };
            let written = card.write(place, &sector, self.latch);
            let mut log = (self.log)();
            if written.is_err() { return log.end(written, self.latch); }
            // The text may have run ahead of the file's room meanwhile.
            if let Some(open) = &mut log.open { (open.generation, open.done) = (generation + 1, open.done.max(done)); }
        }
    }

    fn turn<R>(&mut self, work: impl FnOnce(&mut Card<M>, &Latch) -> Result<R, Fault>) -> Result<R, Fault> {
        let Some(_turn) = (self.claim)() else { return Err(Fault::Stopped) };
        let until_us = (self.until_us)();
        {
            let mut log = (self.log)();
            if self.latch.get().is_some() { return Err(Fault::Stopped); }
            // A write that the card has not confirmed yet comes first.
            log.settle(until_us.min(self.io.now_us() + DATA_US), self.latch)?;
        }
        let mut card = Card::open(self.io, OPEN_US, false)?;
        (card.limit, card.until) = (card.limit.min(until_us), until_us);
        (self.log)().at_work = Some(card.clone());
        let done = work(&mut card, self.latch);
        (self.log)().at_work = None;
        done.map_err(|e| {
            let fault = card.unread.take().unwrap_or(e);
            if self.latch.is_programming() {
                let mut log = (self.log)();
                // Whoever resets the board waits for it in the log; close `open` if settle cannot finish now.
                log.unsettled = Some(card);
                // A kernel that fails does that itself, and still writes its report.
                if log.settle(until_us.min(self.io.now_us() + DATA_US), self.latch).is_err_and(|e| e != Fault::Stopped) {
                    log.open = None;
                }
            } else {
                // The card may still be sending the sector, and the log's next write needs it ready.
                card.leave_ready();
            }
            fault
        })
    }

    /// The sectors from `from` up to `end`, as far as one turn gets. Returns where the next one starts.
    fn some(card: &mut Card<M>, latch: &Latch, from: u32, end: u32, mut one: impl FnMut(&mut Card<M>, u32) -> Result<(), Fault>) -> Result<u32, Fault> {
        let began = card.io.now_us();
        for n in from..end.min(from + TURN_SECTORS) {
            if latch.get().is_some() { return Err(Fault::Stopped); }
            if card.io.now_us() - began > TURN_US { return Ok(n); }
            one(card, n)?;
        }
        Ok(end.min(from + TURN_SECTORS))
    }

    /// `BOOT_A_LEFT` as it is on the card, if it could also be changed. Writes nothing.
    pub fn boot_a_left(&mut self, _: Armed, env: &mut [u8; ENV_BYTES]) -> Result<u8, Fault> {
        self.turn(|card, _| {
            let sectors = card.sectors;
            let region = Slot::find_uboot_env(card, sectors)?;
            read_env(card, region, env)
        })
    }

    /// Sets `BOOT_A_LEFT` to 0 or 1, with one write of the environment's first sector, or none if it is that
    /// already. Then the whole environment must read back as it should be.
    pub fn set_boot_a_left(&mut self, _: Armed, env: &mut [u8; ENV_BYTES], left: u8) -> Result<(), Fault> {
        self.turn(|card, latch| {
            let sectors = card.sectors;
            let region = Slot::find_uboot_env(card, sectors)?;
            read_env(card, region, env)?;
            let dirty = UbootEnv::set_boot_a_left(env, left).map_err(Fault::EnvEdit)?;
            let (stored, _) = env.as_chunks::<SECTOR>();
            if !dirty.is_empty() {
                if dirty.mask != 1 { return Err(Fault::Env("more than one sector to write")); }
                card.write(region.first(), &stored[0], latch)?;
                card.allow(DATA_US);
            }
            let mut sector = [0; SECTOR];
            for (lba, expected) in (region.start()..).zip(stored) {
                LbaRead::read(card, lba, &mut sector).map_err(|_| Fault::Env("read"))?;
                if sector != *expected { return Err(Fault::ReadBack((lba - region.start()) as u32)); }
            }
            // What was compared is valid, and has the value and slot B's attempts.
            match UbootEnv::validate(env).map_err(Fault::EnvEdit)? {
                BootState { order_has_a: true, order_has_b: true, boot_a_left: Some(a), boot_b_left: Some(1..), .. } if a == u32::from(left) => Ok(()),
                _ => Err(Fault::Env("the slots are not as they were set")),
            }
        })
    }

    /// Checks `/boot/Image-makepados` by reads alone.
    pub fn find_slot_a_image(&mut self, _: Armed) -> Result<ImageFile, Fault> {
        self.turn(|card, _| {
            let sectors = card.sectors;
            let slot = Slot::find(card, sectors)?;
            ImageFile::find(card, slot)
        })
    }

    /// Replaces the image that slot A boots. Nothing is written unless `image` is one for this board with this
    /// digest, and both places are in order. From before the first sector of it until all of it has been read
    /// back, `BOOT_A_LEFT` is 0: whatever goes wrong meanwhile, the next boot is the stock system's. At the end
    /// it is 1. `feed` is called between turns.
    pub fn flash_slot_a_image(&mut self, armed: Armed, env: &mut [u8; ENV_BYTES], image: &[u8], sha256: &[u8; 32], mut feed: impl FnMut()) -> Result<(), Fault> {
        Arm64ImageHeader::verify(image, MAX_TRANSFER_BYTES, sha256).map_err(Fault::Image)?;
        let file = self.find_slot_a_image(armed)?;
        feed();
        self.set_boot_a_left(armed, env, 0)?;
        let mut next = 0;
        while next < ImageFile::SECTORS {
            feed();
            next = self.turn(|card, latch| Self::some(card, latch, next, ImageFile::SECTORS, |card, n| {
                let at = file.writable(n).ok_or(Fault::ReadBack(n))?;
                card.write(at, &padded(image, n), latch)
            }))?;
        }
        let (mut next, mut hash) = (0, Sha256::new());
        while next < ImageFile::SECTORS {
            feed();
            next = self.turn(|card, latch| Self::some(card, latch, next, ImageFile::SECTORS, |card, n| {
                let mut sector = [0; SECTOR];
                card.allow(DATA_US);
                LbaRead::read(card, file.start + u64::from(n), &mut sector).map_err(|_| Fault::ReadBack(n))?;
                if sector != padded(image, n) { return Err(Fault::ReadBack(n)); }
                let len = image.len().saturating_sub(n as usize * SECTOR).min(SECTOR);
                hash.update(&sector[..len]);
                Ok(())
            }))?;
        }
        if hash.finalize() != *sha256 { return Err(Fault::Image(ImageError::BadDigest)); }
        feed();
        self.set_boot_a_left(armed, env, 1)
    }
}

/// Why a record was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Reason {
    Early = 1,
    Progress = 2,
    Fatal = 3,
    TrialEnd = 4,
}

impl Reason {
    /// The kernel is about to stop: nothing is logged after it.
    fn is_last(self) -> bool { matches!(self, Self::Fatal | Self::TrialEnd) }
}

/// What a failing core has to know without the log's lock. Why the kernel stops: the first reason
/// stays, and ends every flush but the last one. And whether the card may still be storing a write.
pub struct Latch {
    reason: AtomicU32,
    programming: AtomicBool,
}

impl Latch {
    pub const fn new() -> Self { Self { reason: AtomicU32::new(0), programming: AtomicBool::new(false) } }

    /// For a test that fails the kernel more than once.
    #[cfg(test)]
    pub fn clear(&self) {
        self.reason.store(0, Ordering::Release);
        self.programming.store(false, Ordering::Release);
    }

    /// False if another core was first.
    pub fn set(&self, reason: Reason) -> bool {
        self.reason.compare_exchange(0, reason as u32, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    pub fn get(&self) -> Option<Reason> {
        [Reason::Fatal, Reason::TrialEnd].into_iter().find(|&r| r as u32 == self.reason.load(Ordering::Acquire))
    }

    /// A write was sent, and the card has not said since that it is done.
    pub fn is_programming(&self) -> bool { self.programming.load(Ordering::Acquire) }
}

impl Default for Latch {
    fn default() -> Self { Self::new() }
}

/// What `open` found.
#[derive(Clone, Copy, Debug)]
pub struct Opened {
    pub region: Region,
    /// The number of this boot.
    pub boot: u32,
    pub setup: Setup,
}

impl Opened {
    /// Whether the card promises that a power cut during a write leaves older data alone.
    pub fn wr_data_rel_usr(&self) -> bool { self.setup.wr_rel_set & 1 != 0 }
}

struct Open<M> {
    card: Card<M>,
    region: Region,
    boot: u32,
    /// The generation of the next record.
    generation: u32,
    /// Bytes logged in this boot, and how many of them no longer wait for a flush.
    logged: u64,
    done: u64,
}

impl<M> Open<M> {
    /// The record of `generation` with the front of the `waiting` bytes of this boot, and where they end.
    fn record(&self, text: &[u8; TEXT], generation: u32, waiting: Range<u64>, reason: Reason, ticks: u32, now_us: u64) -> (Sector, u64) {
        let at = waiting.start;
        let len = (waiting.end - at).min(RECORD_TEXT as u64) as usize;
        let mut sector = [0; SECTOR];
        sector[..4].copy_from_slice(&RECORD_MAGIC);
        let size_and_reason = len as u32 | (reason as u32) << 16;
        let words = [generation, self.boot, at as u32, size_and_reason, (now_us / 1000) as u32, ticks];
        for (to, word) in sector[4..].chunks_exact_mut(4).zip(words) { to.copy_from_slice(&word.to_le_bytes()); }
        for (to, at) in sector[RECORD_HEADER..][..len].iter_mut().zip(at..) { *to = text[(at % TEXT as u64) as usize]; }
        let crc = crc32_ieee(&sector);
        sector[RECORD_CRC..RECORD_HEADER].copy_from_slice(&crc.to_le_bytes());
        (sector, at + len as u64)
    }
}

/// Whether a flush may start one more write. `Card::write` looks at the second limit again, right before the
/// command.
fn flush_has_time(began_us: u64, now_us: u64, until_us: u64) -> Result<(), Fault> {
    if now_us.saturating_sub(began_us) > LAST_WRITE_US || until_us.saturating_sub(now_us) < SETTLE_US { Err(Fault::Deadline(WRITE_BLOCK)) } else { Ok(()) }
}

/// The log. It takes nothing before `open`.
pub struct EmmcLog<M> {
    open: Option<Open<M>>,
    /// The failure that ended the log.
    ended: Option<Fault>,
    /// The card, if the log ended without its word that it has stored the last write.
    unsettled: Option<Card<M>>,
    /// The card of an [`Access`] that is no flush, while it works without the log.
    at_work: Option<Card<M>>,
    /// The text that waits: byte n of the boot is at n modulo the size.
    text: [u8; TEXT],
}

impl<M: MmioSpace + Copy> EmmcLog<M> {
    /// For a core that ends the kernel and took the card, at `io`, from a thread asleep in the middle of a transfer,
    /// which never goes on. Whoever that was, log or not, the controller's clocks run and its interrupt goes out
    /// no more. The next `flush` or `settle` ends that transfer first. What was being written goes out again,
    /// to the same record.
    pub fn take_over(&mut self, io: M) {
        io.write32(SIGNAL_ENABLE, 0);
        let card = self.at_work.take().or_else(|| self.open.as_ref().map(|open| open.card.clone()));
        self.unsettled = card.or(self.unsettled.take());
    }
}

impl<M: MmioSpace> EmmcLog<M> {
    pub const fn new() -> Self { Self { open: None, ended: None, unsettled: None, at_work: None, text: [0; TEXT] } }

    /// Finds the file and starts this boot's log in it. Writes nothing. Only with an armed
    /// watchdog: a bus that hangs here would hold the board for ever. `require_wr_rel_usr` refuses
    /// a card that may harm older data if the power is cut during a write.
    pub fn open(&mut self, io: M, _: Armed, require_wr_rel_usr: bool) -> Result<Opened, Fault> {
        self.open = None;
        let mut card = Card::open(io, OPEN_US, require_wr_rel_usr)?;
        let sectors = card.sectors;
        let found = Slot::find(&mut card, sectors).and_then(|slot| Region::find(&mut card, slot))
            .and_then(|region| Ok((region, region.newest(&mut card)?)));
        // A failed read is the cause, whatever was being looked for.
        let (region, (generation, boot)) = found.map_err(|e| card.unread.unwrap_or(e))?;
        let (generation, boot) = generation.checked_add(1).zip(boot.checked_add(1)).ok_or(Fault::Mark("generation"))?;
        let setup = card.setup;
        self.open = Some(Open { card, region, boot, generation, logged: 0, done: 0 });
        Ok(Opened { region, boot, setup })
    }

    /// Adds `text`. If more waits than the file can hold, the oldest is given up.
    pub fn append(&mut self, mut text: &[u8]) {
        let Some(open) = &mut self.open else { return };
        while !text.is_empty() {
            let at = (open.logged % TEXT as u64) as usize;
            let (now, later) = text.split_at(text.len().min(TEXT - at));
            self.text[at..at + now.len()].copy_from_slice(now);
            open.logged += now.len() as u64;
            text = later;
        }
        let room = open.region.records() as u64 * RECORD_TEXT as u64;
        open.done = open.done.max(open.logged.saturating_sub(room));
    }

    /// Writes what waits into new records. Once `latch` is set, only the last flush writes: it
    /// starts with the newest text, always leaves a record of its reason, and ends the log. So
    /// does the first failure: after it the card is only asked for its status, by `settle`. The last
    /// flush of a log that failed earlier returns that failure, which nobody may have printed.
    /// A reset may come at `until_us` on the card's clock: no write starts too late to end before it.
    /// For whoever has both the log and the card. Other cores must not wait for the log that long, so a kernel
    /// that runs has [`Access::flush`].
    pub fn flush(&mut self, reason: Reason, ticks: u32, latch: &Latch, until_us: u64) -> Result<(), Fault> {
        let last = reason.is_last();
        // Only after `take_over` is there a card to settle next to an open log.
        if let Some(now) = self.open.as_ref().map(|open| open.card.io.now_us()) {
            if let Err(e) = self.settle(until_us.min(now + DATA_US), latch) {
                (self.open, self.ended) = (None, Some(e));
                return Err(e);
            }
        }
        let Some(open) = &mut self.open else { return self.ended.filter(|_| last).map_or(Ok(()), Err) };
        let (began, first, from) = (open.card.io.now_us(), open.generation, open.done);
        open.card.until = until_us;
        let records = (open.logged - from).div_ceil(RECORD_TEXT as u64).max(u64::from(last)) as u32;
        let mut written = Ok(());
        for n in 0..records {
            // The last flush writes the rest.
            if !last && latch.get().is_some() { return Ok(()); }
            let now = open.card.io.now_us();
            written = flush_has_time(began, now, until_us);
            if written.is_err() { break; }
            let n = if last { records - 1 - n } else { n };
            let (sector, done) = open.record(&self.text, first + n, from + u64::from(n) * RECORD_TEXT as u64..open.logged, reason, ticks, now);
            written = open.region.writable(first + n).and_then(|at| open.card.write(at, &sector, latch));
            if written.is_err() { break; }
            if !last { (open.generation, open.done) = (first + n + 1, done); }
        }
        if last || written.is_err() { self.end(written, latch) } else { written }
    }

    /// Ends the log with the answer of its last write, and returns that.
    fn end(&mut self, written: Result<(), Fault>, latch: &Latch) -> Result<(), Fault> {
        self.ended = written.err();
        self.unsettled = self.open.take().map(|open| open.card).filter(|_| latch.is_programming());
        written
    }

    /// Ends the log. What waits for a flush is lost.
    pub fn close(&mut self) { self.open = None; }

    /// Asks a card that may still be storing the last write until it is done, up to `until_us`. `Stopped` leaves
    /// that to the core that ends the kernel.
    fn settle(&mut self, until_us: u64, latch: &Latch) -> Result<(), Fault> {
        let Some(card) = &mut self.unsettled else { return Ok(()) };
        (card.limit, card.until) = (until_us, until_us);
        card.recover()?;
        self.unsettled = None;
        latch.programming.store(false, Ordering::Release);
        Ok(())
    }
}

/// The log, once no other core has it. One that died with it never gives it back: ends at `until_us`.
pub fn wait_for_log<L>(io: &impl MmioSpace, until_us: u64, mut log: impl FnMut() -> Option<L>) -> Result<L, Fault> {
    loop {
        if let Some(log) = log() { return Ok(log); }
        if io.now_us() >= until_us { return Err(Fault::Held); }
        io.delay_us(10);
    }
}

/// Holds a reset back while the card may be storing a write, as a reset in the middle of one can
/// harm it. Ends at `until_us` on `io`'s clock, before the watchdog would reset anyway. `log` is the
/// log, unless another core has it: that one ends its write by itself, or never if it has failed.
pub fn before_reset<M: MmioSpace, L: DerefMut<Target = EmmcLog<M>>>(io: &impl MmioSpace, latch: &Latch, until_us: u64, mut log: impl FnMut() -> Option<L>) -> Result<(), Fault> {
    while latch.is_programming() {
        if let Some(mut log) = log() {
            let settled = log.settle(until_us, latch);
            // The kernel has failed meanwhile: from now on `log` is for its last words, and so for this too.
            if settled != Err(Fault::Stopped) { return settled; }
        }
        if io.now_us() >= until_us { return Err(Fault::Held); }
        io.delay_us(10);
    }
    Ok(())
}

impl<M: MmioSpace> Default for EmmcLog<M> {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_region_never_leaves_its_slot() {
        let slot = Slot { first: 1000, last: 1999 };
        for (start, count, fits) in [(1000, 3, true), (1872, 128, true), (1744, 256, true), (999, 3, false), (0, 128, false), (1873, 128, false),
            (2000, 3, false), (1000, 2, false), (1000, 0, false), (1000, 257, false), (u64::MAX, 3, false), (u64::MAX - 1, 3, false)] {
            assert_eq!(Region::new(slot, start, count).is_some(), fits, "{start} + {count}");
        }
        let region = Region::new(slot, 1872, 128).unwrap();
        // Record 0 follows the head, and the last of 126 precedes the tail.
        assert_eq!([0, 125, 126, 127, u32::MAX].map(|g| region.record(g)), [Some(1873), Some(1998), Some(1873), Some(1874), Some(1873 + u64::from(u32::MAX % 126))]);
        // Even a region that was not made by `new` stays inside.
        for (start, count) in [(998, 128), (1999, 128), (u64::MAX, 128), (1000, 0), (1000, 2)] {
            assert_eq!(Region { slot, start, count }.record(0), None, "{start} + {count}");
        }
    }
}

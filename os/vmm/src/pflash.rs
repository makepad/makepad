//! A NOR flash chip with the Common Flash Interface and the Intel command set, one byte wide:
//! where a UEFI firmware keeps its variables.
//!
//! The firmware tells such a chip from RAM and ROM by writing commands to it. Reads give the
//! array's bytes until a command asks for something else. Programming only clears bits, and an
//! erase sets a whole block to ones. The guest gets at the chip through exits alone, so every
//! command arrives here in order.
//!
//! The firmware's code needs no chip: it is a read-only RAM slot ([`crate::boot_uefi`]).

use crate::snapshot::{save_bytes, state_fields, SaveState, SnapError, StateReader};

/// The erase unit.
pub const BLOCK: usize = 4096;
/// How much one buffered program command can write.
const BUFFER: usize = 256;

const READY: u8 = 1 << 7;
const ERASE_ERROR: u8 = 1 << 5;
const PROGRAM_ERROR: u8 = 1 << 4;

const MANUFACTURER_INTEL: u8 = 0x89;
const DEVICE_ID: u8 = 0x18;

/// What the next access means.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Array = 0,
    Status = 1,
    Id = 2,
    Query = 3,
    /// The next write is data.
    Program = 4,
    /// The next write must confirm.
    Erase = 5,
    Lock = 6,
    /// The next write is the number of bytes to come, less one.
    BufferCount = 7,
    BufferData = 8,
    BufferConfirm = 9,
}

impl SaveState for Mode {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        (*self as u8).save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        use Mode::*;
        let saved = r.read::<u8>()?;
        let modes = [Array, Status, Id, Query, Program, Erase, Lock, BufferCount, BufferData, BufferConfirm];
        *self = *modes.get(usize::from(saved)).ok_or(SnapError::Invalid)?;
        Ok(())
    }
}

/// A buffered program: the aligned window it writes to and that window's new contents.
struct Buffer {
    /// `None` until the first byte of data names it.
    window: Option<u32>,
    left: u32,
    bytes: [u8; BUFFER],
}

state_fields!(Buffer { window, left, bytes });

pub struct PFlash {
    data: Vec<u8>,
    mode: Mode,
    status: u8,
    buffer: Buffer,
}

impl PFlash {
    /// `None` for contents that are not whole blocks, or more than the block count can say.
    pub fn new(contents: Vec<u8>) -> Option<Self> {
        let blocks = contents.len() / BLOCK;
        (contents.len() % BLOCK == 0 && (1..=1 << 16).contains(&blocks)).then(|| Self::with(contents))
    }

    fn with(data: Vec<u8>) -> Self {
        Self { data, mode: Mode::Array, status: READY, buffer: Buffer { window: None, left: 0, bytes: [0; BUFFER] } }
    }

    /// A chip to [`load`](SaveState::load) a saved one into.
    pub(crate) fn blank() -> Self {
        Self::with(Vec::new())
    }

    /// The array, as the host should keep it for the next start.
    pub fn contents(&self) -> &[u8] {
        &self.data
    }

    /// The answer to a CFI query, by offset.
    fn query(&self, at: usize) -> u8 {
        let blocks = (self.data.len() / BLOCK - 1) as u16;
        let unit = (BLOCK / 256) as u16;
        match at {
            0x10..=0x12 => b"QRY"[at - 0x10],
            0x13 => 1,    // the Intel command set
            0x15 => 0x31, // where its own table is
            0x1B => 0x45, // supply voltage: 4.5 V to 5.5 V
            0x1C => 0x55,
            // Typical times as powers of two (us, us, ms), then the factor to the longest.
            0x1F | 0x20 => 7,
            0x21 => 10,
            0x23..=0x25 => 4,
            0x27 => self.data.len().next_power_of_two().trailing_zeros() as u8,
            0x2A => BUFFER.trailing_zeros() as u8,
            0x2C => 1, // one region of equal blocks
            0x2D | 0x2E => blocks.to_le_bytes()[at - 0x2D],
            0x2F | 0x30 => unit.to_le_bytes()[at - 0x2F],
            0x31..=0x35 => b"PRI10"[at - 0x31],
            _ => 0,
        }
    }

    fn byte(&self, at: u64) -> u8 {
        let low = (at & 0xFF) as usize;
        match self.mode {
            Mode::Array => usize::try_from(at).ok().and_then(|at| self.data.get(at)).copied().unwrap_or(0xFF),
            Mode::Id => match low {
                0 => MANUFACTURER_INTEL,
                1 => DEVICE_ID,
                _ => 0, // no block is locked
            },
            Mode::Query => self.query(low),
            _ => self.status,
        }
    }

    pub fn read(&self, offset: u64, size: u8) -> u64 {
        let byte = |n| offset.checked_add(n).map_or(0xFF, |at| self.byte(at));
        (0..u64::from(size.min(8))).fold(0, |value, n| value | u64::from(byte(n)) << (8 * n))
    }

    /// Ends an operation. The chip shows its status until it is told otherwise.
    fn finish(&mut self, error: u8) {
        self.status |= READY | error;
        self.mode = Mode::Status;
    }

    pub fn write(&mut self, offset: u64, size: u8, value: u64) {
        let Some(at) = usize::try_from(offset).ok().filter(|&at| at < self.data.len()) else { return };
        let bytes = value.to_le_bytes();
        let bytes = &bytes[..usize::from(size.min(8))];
        let command = value as u8;
        match self.mode {
            Mode::Program => {
                for (cell, byte) in self.data[at..].iter_mut().zip(bytes) {
                    *cell &= byte;
                }
                self.finish(0);
            }
            Mode::Erase if command == 0xD0 => {
                let block = at / BLOCK * BLOCK;
                self.data[block..block + BLOCK].fill(0xFF);
                self.finish(0);
            }
            Mode::Erase => self.finish(ERASE_ERROR | PROGRAM_ERROR),
            Mode::Lock => self.finish(0),
            Mode::BufferCount => {
                self.buffer.window = None;
                self.buffer.left = u32::from(command) + 1;
                self.mode = Mode::BufferData;
            }
            Mode::BufferData => self.fill_buffer(at, bytes),
            Mode::BufferConfirm => {
                let window = self.buffer.window.filter(|_| command == 0xD0);
                if let Some(window) = window {
                    self.data[window as usize..][..BUFFER].copy_from_slice(&self.buffer.bytes);
                }
                self.finish(if window.is_some() { 0 } else { ERASE_ERROR | PROGRAM_ERROR });
            }
            Mode::Array | Mode::Status | Mode::Id | Mode::Query => self.command(command),
        }
    }

    fn fill_buffer(&mut self, at: usize, bytes: &[u8]) {
        let window = at / BUFFER * BUFFER;
        if self.buffer.window.is_none() {
            self.buffer.window = Some(window as u32);
            self.buffer.bytes.copy_from_slice(&self.data[window..window + BUFFER]);
        }
        let start = at - window;
        let fits = self.buffer.window == Some(window as u32) && start + bytes.len() <= BUFFER && bytes.len() as u32 <= self.buffer.left;
        if !fits {
            self.finish(ERASE_ERROR | PROGRAM_ERROR);
            return;
        }
        for (cell, byte) in self.buffer.bytes[start..].iter_mut().zip(bytes) {
            *cell &= byte;
        }
        self.buffer.left -= bytes.len() as u32;
        if self.buffer.left == 0 {
            self.mode = Mode::BufferConfirm;
        }
    }

    fn command(&mut self, command: u8) {
        self.mode = match command {
            0x10 | 0x40 => Mode::Program,
            0x20 => Mode::Erase,
            0x50 => {
                // The ready bit goes too. Firmware for virtual machines knows a flash chip by a
                // status of exactly zero after this command.
                self.status = 0;
                Mode::Array
            }
            0x60 => Mode::Lock,
            0x70 => Mode::Status,
            0x90 => Mode::Id,
            0x98 => Mode::Query,
            0xE8 => {
                self.status |= READY;
                Mode::BufferCount
            }
            _ => Mode::Array, // 0xFF, and whatever this chip does not know
        };
    }
}

impl SaveState for PFlash {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        save_bytes(out, &self.data)?;
        self.mode.save(out)?;
        self.status.save(out)?;
        self.buffer.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        let data = r.bytes(BLOCK << 16)?.to_vec();
        *self = Self::new(data).ok_or(SnapError::Invalid)?;
        self.mode.load(r)?;
        self.status.load(r)?;
        self.buffer.load(r)?;
        let window = self.buffer.window.unwrap_or(0) as usize;
        if window % BUFFER != 0 || window >= self.data.len() || self.buffer.left > BUFFER as u32 {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chip() -> PFlash {
        PFlash::new((0..3 * BLOCK).map(|n| n as u8 | 0x0F).collect()).unwrap()
    }

    fn bytes(chip: &PFlash, at: u64, len: u64) -> Vec<u8> {
        (at..at + len).map(|at| chip.read(at, 1) as u8).collect()
    }

    #[test]
    fn firmware_can_tell_the_chip_from_ram_and_rom() {
        let mut chip = chip();
        assert_eq!(chip.read(0x20, 4), 0x2F2F_2F2F);
        chip.write(0x20, 1, 0x50);
        assert_eq!(chip.read(0x20, 1), 0x2F, "RAM would give the command back");
        chip.write(0x20, 1, 0x70);
        assert_eq!(chip.read(0x20, 1), 0, "ROM would still give its byte");
        chip.write(0x20, 1, 0xFF);
        assert_eq!(chip.read(0x20, 1), 0x2F);
        assert_eq!(chip.read(3 * BLOCK as u64 - 1, 2), 0xFFFF, "nothing past the end");
        assert_eq!(chip.read(u64::MAX, 2), 0xFFFF);

        chip.write(0, 1, 0x90);
        assert_eq!(bytes(&chip, 0, 3), [MANUFACTURER_INTEL, DEVICE_ID, 0]);
        chip.write(0, 1, 0x98);
        assert_eq!(bytes(&chip, 0x10, 6), *b"QRY\x01\0\x31");
        assert_eq!(bytes(&chip, 0x31, 5), *b"PRI10");
        let region = chip.read(0x2D, 4);
        assert_eq!(((region & 0xFFFF) + 1) * (region >> 16) * 256, 3 * BLOCK as u64);
        assert_eq!((chip.read(0x27, 1), chip.read(0x2A, 1)), (14, 8));
        assert!(PFlash::new(vec![0; BLOCK + 1]).is_none() && PFlash::new(Vec::new()).is_none());
    }

    #[test]
    fn programming_clears_bits_and_an_erase_sets_one_block() {
        let mut chip = chip();
        chip.write(0x1000, 1, 0x20);
        chip.write(0x1234, 1, 0xD0);
        assert_eq!(chip.read(0, 1), u64::from(READY));
        chip.write(0, 1, 0xFF);
        assert!(chip.contents()[BLOCK..2 * BLOCK].iter().all(|&b| b == 0xFF));
        assert_eq!((chip.contents()[BLOCK - 1], chip.contents()[2 * BLOCK]), (0xFF, 0x0F));

        chip.write(0x1000, 1, 0x10);
        chip.write(0x1000, 1, 0x3C);
        chip.write(0x1001, 1, 0x40);
        chip.write(0x1001, 4, 0x4433_2211);
        chip.write(0x1000, 1, 0x10);
        chip.write(0x1000, 1, 0xF0);
        chip.write(0x1000, 1, 0xFF);
        assert_eq!(bytes(&chip, 0x1000, 6), [0x30, 0x11, 0x22, 0x33, 0x44, 0xFF]);

        // An erase that is not confirmed changes nothing and says so.
        chip.write(0x1000, 1, 0x20);
        chip.write(0x1000, 1, 0xFF);
        assert_eq!(chip.read(0, 1), u64::from(READY | ERASE_ERROR | PROGRAM_ERROR));
        chip.write(0, 1, 0x50);
        assert_eq!(chip.read(0x1000, 1), 0x30);
        chip.write(0, 1, 0x60);
        chip.write(0, 1, 0xD0);
        assert_eq!(chip.read(0, 1), u64::from(READY));
    }

    #[test]
    fn buffered_programs_stay_in_their_window() {
        let mut chip = chip();
        chip.write(0x2000, 1, 0x20);
        chip.write(0x2000, 1, 0xD0);
        let start = |chip: &mut PFlash, count: u64| {
            chip.write(0x2000, 1, 0xE8);
            assert_eq!(chip.read(0x2000, 1) & u64::from(READY), u64::from(READY));
            chip.write(0x2000, 1, count - 1);
        };
        start(&mut chip, 256);
        for n in 0..32 {
            chip.write(0x2100 + 8 * n, 8, 0x0101_0101_0101_0101 * n);
        }
        assert_eq!(chip.contents()[0x2100], 0xFF, "not before the confirmation");
        chip.write(0x2000, 1, 0xD0);
        assert_eq!((chip.contents()[0x2100], chip.contents()[0x21FF], chip.contents()[0x2200]), (0, 31, 0xFF));

        for (at, size) in [(0x2300, 1), (0x22FE, 4), (0x2200, 8)] {
            chip.write(0, 1, 0x50);
            start(&mut chip, 5);
            chip.write(0x2210, 1, 0);
            chip.write(at, size, 0);
            assert_ne!(chip.read(0, 1) as u8 & PROGRAM_ERROR, 0, "{at:#x}");
        }
        assert!(chip.contents()[0x2200..].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn a_saved_chip_continues_in_the_middle_of_a_command() {
        let mut chip = chip();
        chip.write(0x40, 1, 0xE8);
        chip.write(0x40, 1, 1);
        chip.write(0x40, 1, 0x05);
        let mut copy = PFlash::blank();
        crate::snapshot::round_trip(&chip, &mut copy);
        copy.write(0x41, 1, 0x0A);
        copy.write(0x40, 1, 0xD0);
        assert_eq!(copy.contents()[0x40..0x43], [0x05, 0x0A, 0x4F]);
        assert_eq!(chip.contents()[0x40], 0x4F, "the original is untouched");

        let mut saved = Vec::new();
        chip.save(&mut saved).unwrap();
        saved[4 + 3 * BLOCK] = 10; // no such mode
        assert_eq!(copy.load(&mut StateReader::new(&saved)), Err(SnapError::Invalid));
        saved.truncate(BLOCK);
        assert_eq!(copy.load(&mut StateReader::new(&saved)), Err(SnapError::Truncated));
    }
}

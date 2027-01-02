//! A plain display adapter: a linear framebuffer and the Bochs VBE mode registers.
//!
//! UEFI firmware has a driver for it, from which an operating system gets a graphics output
//! until, or instead of, a driver of its own. There is no VGA text mode, palette or acceleration.
//!
//! The framebuffer starts out behind exits. That is right for any access the hypervisor can
//! decode, but slow, and no hypervisor decodes the block copies a system draws with. So the
//! first access asks the machine for a RAM slot at the BAR's address, by which time firmware has
//! put the BAR where it stays. RAM slots cannot move, and neither can the BAR from then on.

use std::sync::RwLock;

use crate::guest_mem::RamBacking;
use crate::pci::{Bar, Identity, PciFunction};
use crate::snapshot::{save_bytes, SaveState, SnapError, StateReader};

pub const INDEX_PORT: u16 = 0x1CE;
/// The data port, which some drivers use at the next aligned address.
pub const DATA_PORTS: std::ops::RangeInclusive<u16> = 0x1CF..=0x1D0;

/// Enough for 2560 x 1600 in 32 bits.
pub const FRAMEBUFFER_SIZE: u64 = 16 << 20;
const BAR_0: u32 = 0x10;

const IDENTITY: Identity = Identity {
    vendor: 0x1234, device: 0x1111, class: 0x0300_0000, subsystem: 0x1100,
    bars: &[Bar { index: 0, size: FRAMEBUFFER_SIZE as u32, wide: false, base: crate::pci::GOP_BAR }],
    msix_table: 0, msix_pending: 0,
};

// Mode registers.
const ID: usize = 0;
const WIDTH: usize = 1;
const HEIGHT: usize = 2;
const DEPTH: usize = 3;
const ENABLE: usize = 4;
const LINE_WIDTH: usize = 6;
const X_OFFSET: usize = 8;
const Y_OFFSET: usize = 9;
const MEMORY_64K: usize = 10;
const REGISTERS: usize = 11;

const VERSIONS: std::ops::RangeInclusive<u16> = 0xB0C0..=0xB0C5;
const ENABLED: u16 = 1;
/// The size and depth registers read as their maxima.
const SHOW_LIMITS: u16 = 1 << 1;
const KEEP_CONTENTS: u16 = 1 << 7;

/// How the framebuffer holds the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// 15, 16, 24 or 32 bits, blue in the lowest.
    pub bits_per_pixel: u32,
    /// Bytes from one line to the next.
    pub stride: u32,
    /// Where the first pixel is.
    offset: u32,
}

/// Where the guest's accesses to the framebuffer go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Trapped,
    /// The guest has touched it: a RAM slot is due.
    SlotDue,
    /// The hypervisor has no slot to give.
    TrappedForGood,
    Slot(u64),
}

pub struct Gop {
    pub(crate) pci: PciFunction<0>,
    index: u16,
    registers: [u16; REGISTERS],
    access: Access,
    framebuffer: Box<dyn RamBacking>,
}

impl Default for Gop {
    fn default() -> Self {
        Self::new()
    }
}

impl Gop {
    pub fn new() -> Self {
        let framebuffer = Box::new(RwLock::new(vec![0; FRAMEBUFFER_SIZE as usize]));
        Self { pci: PciFunction::new(&IDENTITY), index: 0, registers: Self::power_on(), access: Access::Trapped, framebuffer }
    }

    fn power_on() -> [u16; REGISTERS] {
        let mut registers = [0; REGISTERS];
        registers[ID] = *VERSIONS.end();
        registers[MEMORY_64K] = (FRAMEBUFFER_SIZE >> 16) as u16;
        registers
    }

    pub fn handles_port(port: u16) -> bool {
        port == INDEX_PORT || DATA_PORTS.contains(&port)
    }

    pub fn config_dword(&self, reg: u32) -> u32 {
        self.pci.config_dword(reg)
    }

    pub fn config_write(&mut self, reg: u32, size: u8, value: u32) {
        if self.pci.config_write(reg, size, value) {
            self.pci.reset(&IDENTITY);
            self.registers = Self::power_on();
        }
        if let Access::Slot(gpa) = self.access {
            // Let the guest size the BAR, but not move it.
            let sizing = !(FRAMEBUFFER_SIZE as u32 - 1);
            if self.pci.config_dword(BAR_0) != sizing {
                self.pci.config_write(BAR_0, 4, gpa as u32);
            }
        }
    }

    pub fn pio_read(&self, port: u16, size: u8) -> u32 {
        if size != 2 {
            return u32::MAX;
        }
        if port == INDEX_PORT {
            return self.index.into();
        }
        let index = usize::from(self.index);
        let limits = self.registers[ENABLE] & SHOW_LIMITS != 0;
        match index {
            WIDTH if limits => 2560,
            HEIGHT if limits => 1600,
            DEPTH if limits => 32,
            LINE_WIDTH => self.line_width(),
            _ => self.registers.get(index).copied().unwrap_or(0).into(),
        }
    }

    pub fn pio_write(&mut self, port: u16, size: u8, value: u32) {
        let value = value as u16;
        if size != 2 {
            return;
        }
        if port == INDEX_PORT {
            self.index = value;
            return;
        }
        let was_on = self.mode().is_some();
        match usize::from(self.index) {
            ID if !VERSIONS.contains(&value) => {}
            MEMORY_64K | REGISTERS.. => {}
            index => self.registers[index] = value,
        }
        if usize::from(self.index) == ENABLE && !was_on && value & KEEP_CONTENTS == 0 {
            if let Some(mode) = self.mode() {
                self.framebuffer.fill(mode.offset as usize, mode.len(), 0);
            }
        }
    }

    fn line_width(&self) -> u32 {
        self.registers[LINE_WIDTH].max(self.registers[WIDTH]).into()
    }

    /// The current mode, or `None` while the display is off or set to something it cannot show.
    pub fn mode(&self) -> Option<Mode> {
        let [width, height, bits_per_pixel, x, y] = [WIDTH, HEIGHT, DEPTH, X_OFFSET, Y_OFFSET].map(|n| u64::from(self.registers[n]));
        let pixel = match bits_per_pixel {
            15 | 16 => 2,
            24 => 3,
            32 => 4,
            _ => return None,
        };
        let stride = u64::from(self.line_width()) * pixel;
        let offset = y * stride + x * pixel;
        let on = self.registers[ENABLE] & ENABLED != 0 && width != 0 && height != 0;
        let fits = on && offset + (height - 1) * stride + width * pixel <= FRAMEBUFFER_SIZE;
        fits.then_some(Mode {
            width: width as u32, height: height as u32, bits_per_pixel: bits_per_pixel as u32,
            stride: stride as u32, offset: offset as u32,
        })
    }

    /// Copies the picture into `pixels`, [`Mode::stride`] bytes for every line but the last,
    /// which ends with its last pixel.
    pub fn copy_picture(&self, pixels: &mut Vec<u8>) -> Option<Mode> {
        let mode = self.mode()?;
        pixels.resize(mode.len(), 0);
        self.framebuffer.read(mode.offset as usize, pixels);
        Some(mode)
    }

    fn offset(&self, gpa: u64, size: u8) -> Option<usize> {
        self.pci.decode(gpa, size).map(|(_, offset)| offset as usize)
    }

    fn touch(&mut self) {
        if self.access == Access::Trapped {
            self.access = Access::SlotDue;
        }
    }

    pub fn mmio_read(&mut self, gpa: u64, size: u8) -> Option<u64> {
        let offset = self.offset(gpa, size)?;
        self.touch();
        let mut bytes = [0; 8];
        self.framebuffer.read(offset, &mut bytes[..usize::from(size)]);
        Some(u64::from_le_bytes(bytes))
    }

    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) -> bool {
        let Some(offset) = self.offset(gpa, size) else { return false };
        self.touch();
        self.framebuffer.write(offset, &value.to_le_bytes()[..usize::from(size)]);
        true
    }

    /// Where the guest expects a RAM slot of [`FRAMEBUFFER_SIZE`] that it does not have yet.
    pub fn slot_due(&self) -> Option<u64> {
        (self.access == Access::SlotDue).then(|| u64::from(self.pci.config_dword(BAR_0) & !15))
    }

    /// The RAM slot the framebuffer is in.
    pub fn slot(&self) -> Option<u64> {
        if let Access::Slot(gpa) = self.access { Some(gpa) } else { None }
    }

    /// Nothing can be mapped where the BAR is now. The next access asks again: the guest may
    /// have moved it.
    pub fn defer_slot(&mut self) {
        if self.access == Access::SlotDue {
            self.access = Access::Trapped;
        }
    }

    /// Moves the framebuffer into a new slot at `gpa`. Without one it stays behind exits.
    pub fn move_to_slot(&mut self, gpa: u64, slot: Option<Box<dyn RamBacking>>) {
        let Some(slot) = slot else {
            self.access = Access::TrappedForGood;
            return;
        };
        let mut chunk = vec![0; 1 << 16];
        for offset in (0..FRAMEBUFFER_SIZE as usize).step_by(chunk.len()) {
            self.framebuffer.read(offset, &mut chunk);
            slot.write(offset, &chunk);
        }
        self.framebuffer = slot;
        self.access = Access::Slot(gpa);
    }

    /// Gives a restored adapter its slot, which came with the RAM.
    pub fn attach_slot(&mut self, slot: Box<dyn RamBacking>) {
        assert_eq!(slot.len() as u64, FRAMEBUFFER_SIZE);
        self.framebuffer = slot;
    }
}

impl Mode {
    /// Bytes from the first pixel to the last.
    fn len(&self) -> usize {
        ((self.height - 1) * self.stride + self.width * self.bits_per_pixel.div_ceil(8)) as usize
    }
}

// Pixels in a slot are saved with the RAM.
impl SaveState for Gop {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.pci.save(out)?;
        self.index.save(out)?;
        self.registers.save(out)?;
        self.slot().save(out)?;
        if self.slot().is_none() {
            let mut pixels = vec![0; FRAMEBUFFER_SIZE as usize];
            self.framebuffer.read(0, &mut pixels);
            pixels.truncate(pixels.iter().rposition(|&b| b != 0).map_or(0, |last| last + 1));
            save_bytes(out, &pixels)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.pci.load(r)?;
        self.index.load(r)?;
        self.registers.load(r)?;
        match r.read::<Option<u64>>()? {
            Some(gpa) if gpa % FRAMEBUFFER_SIZE != 0 || gpa >= 1 << 32 => return Err(SnapError::Invalid),
            Some(gpa) => self.access = Access::Slot(gpa),
            None => {
                self.access = Access::Trapped;
                self.framebuffer.write(0, r.bytes(FRAMEBUFFER_SIZE as usize)?);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const BASE: u64 = 0xD000_0000;

    /// What a driver writes to show a 32-bit mode, as (port, value).
    pub fn mode_set(width: u16, height: u16) -> Vec<(u16, u16)> {
        [(ENABLE, 0), (X_OFFSET, 0), (Y_OFFSET, 0), (DEPTH, 32), (WIDTH, width), (LINE_WIDTH, width), (HEIGHT, height), (ENABLE, ENABLED | 0x40)]
            .into_iter().flat_map(|(register, value)| [(INDEX_PORT, register as u16), (0x1D0, value)]).collect()
    }

    fn set(gop: &mut Gop, register: usize, value: u16) {
        gop.pio_write(INDEX_PORT, 2, register as u32);
        gop.pio_write(*DATA_PORTS.start(), 2, value.into());
    }

    fn get(gop: &mut Gop, register: usize) -> u32 {
        gop.pio_write(INDEX_PORT, 2, register as u32);
        gop.pio_read(*DATA_PORTS.end(), 2)
    }

    fn adapter(width: u16, height: u16) -> Gop {
        let mut gop = Gop::new();
        gop.config_write(BAR_0, 4, BASE as u32);
        gop.config_write(4, 2, 7);
        for (port, value) in mode_set(width, height) {
            gop.pio_write(port, 2, value.into());
        }
        gop
    }

    #[test]
    fn modes_switch_clear_and_reject_what_does_not_fit() {
        let mut gop = adapter(1024, 768);
        assert_eq!((get(&mut gop, ID), get(&mut gop, MEMORY_64K)), (0xB0C5, 256));
        assert_eq!((gop.config_dword(0), gop.config_dword(8), gop.config_dword(4) & 7), (0x1111_1234, 0x0300_0000, 7));
        assert!(gop.mmio_write(BASE + 1024 * 4 + 8, 4, 0x0011_2233));
        assert_eq!(gop.mmio_read(BASE + 1024 * 4 + 8, 4), Some(0x0011_2233));
        assert_eq!(gop.mmio_read(BASE - 4, 4), None);
        let mut picture = Vec::new();
        let mode = gop.copy_picture(&mut picture).unwrap();
        assert_eq!((mode.width, mode.height, mode.stride, picture.len()), (1024, 768, 4096, 1024 * 768 * 4));
        assert_eq!(picture[4104..4108], [0x33, 0x22, 0x11, 0]);

        // Scrolling: line one is now the first.
        set(&mut gop, Y_OFFSET, 1);
        gop.copy_picture(&mut picture).unwrap();
        assert_eq!(picture[8..12], [0x33, 0x22, 0x11, 0]);
        // A mode set clears the screen, unless it is asked not to.
        set(&mut gop, ENABLE, 0);
        assert_eq!(gop.copy_picture(&mut picture), None);
        set(&mut gop, ENABLE, ENABLED | KEEP_CONTENTS);
        assert_eq!(gop.mmio_read(BASE + 4104, 4), Some(0x0011_2233));
        for (port, value) in mode_set(800, 600) {
            gop.pio_write(port, 2, value.into());
        }
        assert_eq!((gop.mode().unwrap().stride, gop.mmio_read(BASE + 4104, 4)), (3200, Some(0)));

        set(&mut gop, ENABLE, SHOW_LIMITS);
        assert_eq!([WIDTH, HEIGHT, DEPTH].map(|n| get(&mut gop, n)), [2560, 1600, 32]);
        set(&mut gop, ENABLE, ENABLED);
        for (register, value) in [(HEIGHT, u16::MAX), (Y_OFFSET, u16::MAX), (LINE_WIDTH, u16::MAX), (DEPTH, 8), (WIDTH, 0)] {
            let mut bad = adapter(640, 480);
            set(&mut bad, register, value);
            assert_eq!(bad.mode(), None, "register {register}");
        }
        set(&mut gop, 77, 1);
        assert_eq!(get(&mut gop, 77), 0);
    }

    #[test]
    fn the_first_access_brings_a_slot_that_pins_the_bar() {
        let mut gop = adapter(640, 480);
        assert_eq!(gop.slot_due(), None);
        gop.mmio_write(BASE + 40, 8, 0x0102_0304_0506_0708);
        assert_eq!(gop.slot_due(), Some(BASE));
        gop.move_to_slot(BASE, Some(Box::new(RwLock::new(vec![0; FRAMEBUFFER_SIZE as usize]))));
        assert_eq!((gop.slot_due(), gop.slot()), (None, Some(BASE)));
        assert_eq!(gop.mmio_read(BASE + 40, 8), Some(0x0102_0304_0506_0708), "the pixels came along");

        gop.config_write(BAR_0, 4, u32::MAX);
        assert_eq!(gop.config_dword(BAR_0), 0xFF00_0000);
        gop.config_write(BAR_0, 4, 0xC000_0000);
        assert_eq!(gop.config_dword(BAR_0), BASE as u32);
        gop.config_write(0x68, 2, 0x8000); // a function level reset
        assert_eq!((gop.config_dword(BAR_0), gop.mode(), gop.slot()), (BASE as u32, None, Some(BASE)));

        let mut refused = adapter(640, 480);
        refused.mmio_read(BASE, 4);
        refused.move_to_slot(BASE, None);
        refused.mmio_write(BASE, 4, 9);
        assert_eq!((refused.slot_due(), refused.mmio_read(BASE, 4)), (None, Some(9)));
    }

    #[test]
    fn saved_state_holds_the_pixels_only_without_a_slot() {
        let mut gop = adapter(320, 200);
        gop.mmio_write(BASE + 100, 1, 0x7F);
        let mut copy = Gop::new();
        crate::snapshot::round_trip(&gop, &mut copy);
        assert_eq!((copy.mode(), copy.mmio_read(BASE + 100, 1)), (gop.mode(), Some(0x7F)));

        gop.move_to_slot(BASE, Some(Box::new(RwLock::new(vec![0; FRAMEBUFFER_SIZE as usize]))));
        let mut saved = Vec::new();
        gop.save(&mut saved).unwrap();
        assert!(saved.len() < 1024);
        let mut copy = Gop::new();
        crate::snapshot::round_trip(&gop, &mut copy);
        assert_eq!(copy.slot(), Some(BASE));
        let at = saved.len() - 8;
        saved[at] = 1; // a slot no BAR can have
        assert_eq!(Gop::new().load(&mut StateReader::new(&saved)), Err(SnapError::Invalid));
    }
}

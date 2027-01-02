//! Download of the external MCU image (`usb.rtl8822bu`, "Firmware download"). The image is the
//! user's own file. It is validated in full before the device sees any of it.
use crate::frame::{TxDescriptor, TX_DESC_LEN};
use crate::mac::CR_TRANSMITTER;
use crate::regs::{self as r, Bus};
use crate::{desc::Queue, Error, Function};
use alloc::vec::Vec;
use makepad_os_core::drv::Clock;
use makepad_os_core::safe_hw::UsbDeviceCap;

const HEADER_LEN: usize = 64;
const CHECKSUM_LEN: usize = 8;
const CHUNK: usize = 4096;
/// The TX buffer as the on-chip DMA addresses it.
const TX_BUFFER: u32 = 0x1878_0000;
/// Sections below this address are instruction memory.
const DMEM_BASE: u32 = 0x0020_0000;
const READY: u16 = 0xc078;

const DDMA_START: u32 = 1 << 31;
const DDMA_CHECK: u32 = 1 << 29;
const DDMA_ERROR: u32 = 1 << 27;
const DDMA_RESET_CHECK: u32 = 1 << 25;
const DDMA_CONTINUE: u32 = 1 << 24;
const VALID_PAGE: u16 = 1 << 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareError {
    /// The file is no image of this layout: short, or its length is not that of its sections.
    Malformed,
    /// A section did not arrive intact.
    Checksum,
    /// The MCU refused the image's key.
    KeyRejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section<'a> {
    pub address: u32,
    /// With its 8 checksum bytes.
    pub bytes: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Firmware<'a> {
    /// Informative: no known value authenticates an image.
    pub signature: u16,
    pub version: u16,
    pub subversion: u8,
    pub h2c_format: u16,
    /// DMEM, IMEM and optionally EMEM.
    pub sections: Vec<Section<'a>>,
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl<'a> Firmware<'a> {
    pub fn parse(file: &'a [u8]) -> Result<Self, FirmwareError> {
        let (header, mut rest) = file.split_at_checked(HEADER_LEN).ok_or(FirmwareError::Malformed)?;
        let mut sections = Vec::new();
        let extended = header[0x18] & 1 << 4 != 0;
        for (size, address, present) in [(0x24, 0x20, true), (0x30, 0x3c, true), (0x34, 0x38, extended)] {
            if !present {
                continue;
            }
            let size = u32_at(header, size) as usize;
            let address = u32_at(header, address) & !(1 << 31);
            let stored = size.checked_add(CHECKSUM_LEN).filter(|_| size != 0).ok_or(FirmwareError::Malformed)?;
            let (bytes, tail) = rest.split_at_checked(stored).ok_or(FirmwareError::Malformed)?;
            address.checked_add(stored as u32).ok_or(FirmwareError::Malformed)?;
            sections.push(Section { address, bytes });
            rest = tail;
        }
        if !rest.is_empty() {
            return Err(FirmwareError::Malformed);
        }
        Ok(Self {
            signature: u16_at(header, 0),
            version: u16_at(header, 4),
            subversion: header[6],
            h2c_format: u16_at(header, 0x1c),
            sections,
        })
    }
}

impl<D: UsbDeviceCap, C: Clock> Bus<D, C> {
    /// One transfer to reserved page `page`, where the TX buffer keeps it for the MCU's DMA.
    fn upload_page(&mut self, f: &Function, page: u16, boundary: u16, data: &[u8]) -> Result<(), Error> {
        let beacon = self.read8(r::BCN_CTRL)?;
        let software_beacon = self.read8(r::CR + 1)?;
        self.write16(r::FIFOPAGE_CTRL, page & 0x0fff | VALID_PAGE)?;
        self.write8(r::CR + 1, software_beacon | 1)?;
        self.write8(r::BCN_CTRL, beacon & !(1 << 3) | 1 << 4)?;
        let sent = self.send_page(f, data);
        // Restored whether or not the page arrived. The first error is the one to report.
        let restored = self
            .write16(r::FIFOPAGE_CTRL, boundary | VALID_PAGE)
            .and_then(|()| self.write8(r::BCN_CTRL, beacon))
            .and_then(|()| self.write8(r::CR + 1, software_beacon));
        sent.and(restored)
    }

    fn send_page(&mut self, f: &Function, data: &[u8]) -> Result<(), Error> {
        // One more byte keeps the transfer off an exact packet boundary.
        let pad = usize::from((TX_DESC_LEN + data.len()) % 512 == 0);
        let mut transfer = Vec::with_capacity(TX_DESC_LEN + data.len() + pad);
        transfer.extend_from_slice(&TxDescriptor::reserved_page(data.len() + pad).encode());
        transfer.extend_from_slice(data);
        transfer.resize(transfer.len() + pad, 0);
        self.bulk_out_all(f.endpoint(Queue::High).address, &transfer)?;
        self.poll("reserved page", 10, 100_000, |bus| Ok(bus.read16(r::FIFOPAGE_CTRL)? & VALID_PAGE != 0))
    }

    fn dma_idle(&mut self) -> Result<(), Error> {
        self.poll("firmware DMA", 10, 100_000, |bus| Ok(bus.read32(r::DDMA_CONTROL)? & DDMA_START == 0))
    }

    fn download_section(&mut self, f: &Function, section: &Section<'_>) -> Result<(), Error> {
        self.set32(r::DDMA_CONTROL, DDMA_RESET_CHECK)?;
        for (i, chunk) in section.bytes.chunks(CHUNK).enumerate() {
            self.upload_page(f, 0, 0, chunk)?;
            self.dma_idle()?;
            self.write32(r::DDMA_SOURCE, TX_BUFFER + TX_DESC_LEN as u32)?;
            self.write32(r::DDMA_DEST, section.address + (i * CHUNK) as u32)?;
            let more = if i == 0 { 0 } else { DDMA_CONTINUE };
            self.write32(r::DDMA_CONTROL, DDMA_START | DDMA_CHECK | more | chunk.len() as u32)?;
            self.dma_idle()?;
        }
        if self.read32(r::DDMA_CONTROL)? & DDMA_ERROR != 0 {
            return Err(FirmwareError::Checksum.into());
        }
        let arrived = if section.address < DMEM_BASE { 3 << 3 } else { 3 << 5 };
        self.set8(r::MCUFW_CTRL, arrived)
    }

    fn download_sections(&mut self, f: &Function, image: &Firmware<'_>) -> Result<(), Error> {
        self.write8(r::TXDMA_PQ_MAP + 1, 0xc0)?;
        self.write8(r::CR, 0x05)?;
        self.write32(r::H2CQ_CSR, 1 << 31)?;
        self.write16(r::PAGES_HIGH, 0x0200)?;
        self.set32(r::RQPN_CTRL_2, 1 << 31)?;
        self.modify8(r::BCN_CTRL, 3 << 3, 1 << 4)?;
        self.clear8(0x1082, 1)?;
        self.clear8(0x0009, 1 << 6)?;
        self.set8(0x1082, 1)?;
        self.set8(0x0009, 1 << 6)?;
        let control = self.read16(r::MCUFW_CTRL)?;
        self.write16(r::MCUFW_CTRL, control & 0x3800 | 1)?;
        image.sections.iter().try_for_each(|section| self.download_section(f, section))
    }

    fn start_firmware(&mut self, grants: u32) -> Result<(), Error> {
        self.write32(r::TXDMA_STATUS, 1 << 2)?;
        let control = self.read16(r::MCUFW_CTRL)?;
        if control & 0x50 != 0x50 {
            return Err(FirmwareError::Checksum.into());
        }
        self.write16(r::MCUFW_CTRL, control & !1 | 1 << 14)?;
        self.set8(r::CPU_HOLD, 1)?;
        self.set8(r::SYS_CLK_CTRL, 1 << 2)?;
        self.restore_grants(grants)?;
        match self.poll("firmware start", 100, 500_000, |bus| Ok(bus.read16(r::MCUFW_CTRL)? & 0xcfff == READY)) {
            Err(Error::Timeout(_)) if self.read32(r::FW_DIAGNOSTIC)? & 0xffff_ff00 == 0xfaaa_aa00 => {
                Err(FirmwareError::KeyRejected.into())
            }
            started => started,
        }
    }

    pub fn download_firmware(&mut self, f: &Function, image: &Firmware<'_>) -> Result<(), Error> {
        // The resets below may lose the arbiter's word.
        let grants = self.save_grants()?;
        self.clear8(r::SYS_CLK_CTRL, 1 << 2)?;
        self.clear8(r::CPU_HOLD, 1)?;
        let queue_map = self.read8(r::TXDMA_PQ_MAP + 1)?;
        // A profile and a channel come before the transmitter, whatever ran before.
        let engines = self.read8(r::CR)? & !CR_TRANSMITTER;
        let pages = self.read16(r::PAGES_HIGH)?;
        let load = self.read32(r::RQPN_CTRL_2)?;
        let beacon = self.read8(r::BCN_CTRL)?;
        let loaded = self.download_sections(f, image).and_then(|()| {
            self.write8(r::TXDMA_PQ_MAP + 1, queue_map)?;
            self.write8(r::CR, engines)?;
            self.write16(r::PAGES_HIGH, pages)?;
            self.write32(r::RQPN_CTRL_2, load)?;
            self.write8(r::BCN_CTRL, beacon)?;
            self.write32(r::H2CQ_CSR, 1 << 31)?;
            self.start_firmware(grants)
        });
        if loaded.is_err() {
            // The caller powers the chip off. The first error is the one to report.
            let _ = self.clear8(r::MCUFW_CTRL, 1).and_then(|()| self.set8(r::SYS_CLK_CTRL, 1 << 2));
        }
        loaded
    }
}

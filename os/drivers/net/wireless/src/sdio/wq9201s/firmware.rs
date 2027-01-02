//! The owner's firmware images as the loader takes them, checked before the first byte goes out.
#![forbid(unsafe_code)]

use super::wire::{dtop_payload_fits, le32};
use makepad_os_core::crc32::crc32_ieee;

/// The largest payload of one data message.
pub(super) const DATA_BYTES: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Image {
    /// The top-level firmware, loaded by the boot ROM. It loads the others.
    Dtop,
    Oem,
    Bluetooth,
    Phy,
    Wifi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    /// An executable image shorter than its header, or without a body.
    Short,
    Magic(u32),
    WrongType { expected: u32, found: u32 },
    /// The body differs in length from what the header says, or a raw image from the known release.
    Length { expected: usize, found: usize },
    /// The last data message of this body would not fit its blocks.
    Unpadded(usize),
    Crc { expected: u32, found: u32 },
}

/// The header of the three executable images, without the fields that are the same in all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareImageHeader {
    pub img_type: u32,
    pub load_addr: u32,
    pub entry_addr: u32,
    pub body_len: u32,
    pub body_crc32: u32,
}

impl FirmwareImageHeader {
    pub const BYTES: usize = 64;
    /// The first bytes of a file. The fields behind them are words, low byte first.
    pub const MAGIC: u32 = u32::from_le_bytes([0x17, 0x9A, 0xE4, 0xA4]);
    pub const DTOP: u32 = 0x1101;
    pub const WIFI: u32 = 0x1102;
    pub const BLUETOOTH: u32 = 0x1103;

    /// Checks the header of `file` and the whole body behind it. Returns both.
    pub fn parse(file: &[u8], img_type: u32) -> Result<(FirmwareImageHeader, &[u8]), ImageError> {
        let Some((head, body)) = file.split_first_chunk::<{ Self::BYTES }>() else { return Err(ImageError::Short) };
        let magic = le32(head, 0x00);
        if magic != Self::MAGIC {
            return Err(ImageError::Magic(magic));
        }
        let header = FirmwareImageHeader {
            img_type: le32(head, 0x04),
            load_addr: le32(head, 0x08),
            entry_addr: le32(head, 0x0C),
            body_len: le32(head, 0x14),
            body_crc32: le32(head, 0x18),
        };
        if header.img_type != img_type {
            return Err(ImageError::WrongType { expected: img_type, found: header.img_type });
        }
        if body.is_empty() {
            return Err(ImageError::Short);
        }
        if header.body_len as usize != body.len() {
            return Err(ImageError::Length { expected: header.body_len as usize, found: body.len() });
        }
        let crc = crc32_ieee(body);
        if crc != header.body_crc32 {
            return Err(ImageError::Crc { expected: header.body_crc32, found: crc });
        }
        Ok((header, body))
    }
}

/// The contents of the owner's five files, as read from the robot's own storage.
#[derive(Clone, Copy)]
pub struct FirmwareSet<'a> {
    pub dtop: &'a [u8],
    pub oem: &'a [u8],
    pub bt: &'a [u8],
    pub phy: &'a [u8],
    pub wifi: &'a [u8],
}

/// What DTOP is told of an image, and the bytes that follow.
#[derive(Clone, Copy)]
pub(super) struct Loadable<'a> {
    pub id: u32,
    pub load_addr: u32,
    pub entry_addr: u32,
    /// 0 where DTOP is given none.
    pub crc32: u32,
    pub body: &'a [u8],
}

/// A [`FirmwareSet`] whose every image has passed its checks.
pub(super) struct CheckedSet<'a> {
    pub dtop: (FirmwareImageHeader, &'a [u8]),
    pub oem: Loadable<'a>,
    pub bt: Loadable<'a>,
    pub phy: Loadable<'a>,
    pub wifi: Loadable<'a>,
}

/// The raw images carry no length or checksum of their own, so only the known sizes are taken.
const OEM_BYTES: usize = 256;
const PHY_BYTES: usize = 12_288;

impl<'a> FirmwareSet<'a> {
    pub(super) fn check(&self) -> Result<CheckedSet<'a>, (Image, ImageError)> {
        let executable = |image, id, file, img_type| {
            let (header, body) = FirmwareImageHeader::parse(file, img_type).map_err(|e| (image, e))?;
            if !dtop_payload_fits(body.len() % DATA_BYTES) {
                return Err((image, ImageError::Unpadded(body.len())));
            }
            Ok(Loadable { id, load_addr: header.load_addr, entry_addr: header.entry_addr, crc32: header.body_crc32, body })
        };
        let raw = |image, id, body: &'a [u8], expected| {
            if body.len() != expected {
                return Err((image, ImageError::Length { expected, found: body.len() }));
            }
            Ok(Loadable { id, load_addr: 0, entry_addr: 0, crc32: 0, body })
        };
        Ok(CheckedSet {
            dtop: FirmwareImageHeader::parse(self.dtop, FirmwareImageHeader::DTOP).map_err(|e| (Image::Dtop, e))?,
            oem: Loadable { crc32: crc32_ieee(self.oem), ..raw(Image::Oem, 4, self.oem, OEM_BYTES)? },
            bt: executable(Image::Bluetooth, 3, self.bt, FirmwareImageHeader::BLUETOOTH)?,
            phy: raw(Image::Phy, 5, self.phy, PHY_BYTES)?,
            wifi: executable(Image::Wifi, 2, self.wifi, FirmwareImageHeader::WIFI)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::sim::{image, ENTRY, LOAD};
    use super::*;

    #[test]
    fn an_executable_image_is_checked_from_magic_to_crc() {
        let good = image(0x1102, 332);
        let parse = |file: &[u8]| FirmwareImageHeader::parse(file, 0x1102).map(|(header, body)| (header.load_addr, header.entry_addr, body.len()));
        assert_eq!(parse(&good), Ok((LOAD, ENTRY, 332)));
        assert_eq!((parse(&good[..63]), parse(&good[..64])), (Err(ImageError::Short), Err(ImageError::Short)));
        assert_eq!(parse(&good[..395]), Err(ImageError::Length { expected: 332, found: 331 }));
        assert_eq!(FirmwareImageHeader::parse(&good, 0x1101).err(), Some(ImageError::WrongType { expected: 0x1101, found: 0x1102 }));
        let flipped = |at: usize| {
            let mut bad = good.clone();
            bad[at] ^= 1;
            parse(&bad)
        };
        assert_eq!(flipped(0), Err(ImageError::Magic(0xA4E4_9A16)));
        assert_eq!(flipped(0x14), Err(ImageError::Length { expected: 333, found: 332 }));
        for at in [0x18, 64, 395] {
            assert!(matches!(flipped(at), Err(ImageError::Crc { .. })), "{at}");
        }
    }

    #[test]
    fn a_set_names_the_image_that_is_wrong() {
        let (dtop, bt, wifi) = (image(0x1101, 52), image(0x1103, 260), image(0x1102, 332));
        let (oem, phy) = ([7; 256], [9; 12_288]);
        let good = FirmwareSet { dtop: &dtop, oem: &oem, bt: &bt, phy: &phy, wifi: &wifi };
        let checked = good.check().ok().unwrap();
        assert_eq!((checked.oem.crc32, checked.phy.crc32), (crc32_ieee(&oem), 0), "DTOP gets no checksum for the PHY image");
        let odd = image(0x1103, 2229);
        let length = |expected, found| ImageError::Length { expected, found };
        for (set, expected) in [
            (FirmwareSet { dtop: &bt, ..good }, (Image::Dtop, ImageError::WrongType { expected: 0x1101, found: 0x1103 })),
            (FirmwareSet { oem: &oem[1..], ..good }, (Image::Oem, length(256, 255))),
            (FirmwareSet { bt: &odd, ..good }, (Image::Bluetooth, ImageError::Unpadded(2229))),
            (FirmwareSet { phy: &[], ..good }, (Image::Phy, length(12_288, 0))),
            (FirmwareSet { wifi: &[], ..good }, (Image::Wifi, ImageError::Short)),
        ] {
            assert_eq!(set.check().err(), Some(expected));
        }
    }
}

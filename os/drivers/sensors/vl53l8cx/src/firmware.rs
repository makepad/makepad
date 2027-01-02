//! Writes the sensor's firmware, which its owner supplies at run time. None is built in.

use crate::{TofError, TofSpi, Vl53l8cx, PAGE_SELECT, PAGE_SIZE};
use core::num::{NonZeroU16, NonZeroUsize};

/// The manual speaks of about 84 KB.
pub const MAX_FIRMWARE: usize = 3 * PAGE_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareError {
    Empty,
    /// More than `MAX_FIRMWARE`.
    TooLong,
    /// `page_len` is more than a page has.
    PageTooLong,
    /// The last byte would be on a page above 255.
    PageOutOfRange,
    /// A byte would land on `PAGE_SELECT`.
    WritesPageSelect,
}

/// The caller's firmware bytes. Only their number is checked.
#[derive(Clone, Copy)]
pub struct FirmwareImage<'a>(&'a [u8]);

impl<'a> FirmwareImage<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self, FirmwareError> {
        match bytes.len() {
            0 => Err(FirmwareError::Empty),
            len if len > MAX_FIRMWARE => Err(FirmwareError::TooLong),
            _ => Ok(Self(bytes)),
        }
    }
}

/// Where the bytes go: consecutive pages, each from register 0 [PROVISIONAL].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareLayout {
    /// [UNKNOWN]
    pub first_page: u8,
    /// Bytes on each page but the last. Whole pages are `PAGE_SIZE`, but then an image that fills
    /// one is refused: its last byte would land on `PAGE_SELECT`, and what the sensor does with it
    /// is [UNKNOWN].
    pub page_len: NonZeroU16,
}

/// An image with a place for every byte. Making one needs no bus, so an image that cannot be
/// written whole is refused before the sensor sees any of it.
#[derive(Clone, Copy)]
pub struct FirmwarePlan<'a> {
    image: FirmwareImage<'a>,
    layout: FirmwareLayout,
}

impl<'a> FirmwarePlan<'a> {
    pub fn new(image: FirmwareImage<'a>, layout: FirmwareLayout) -> Result<Self, FirmwareError> {
        let len = image.0.len();
        let page_len = usize::from(layout.page_len.get());
        if page_len > PAGE_SIZE {
            return Err(FirmwareError::PageTooLong);
        }
        if usize::from(layout.first_page) + (len - 1) / page_len > usize::from(u8::MAX) {
            return Err(FirmwareError::PageOutOfRange);
        }
        if len.min(page_len) > usize::from(PAGE_SELECT) {
            return Err(FirmwareError::WritesPageSelect);
        }
        Ok(Self { image, layout })
    }
}

/// Writes a plan in steps, so that other work can run in between. It holds the sensor until the
/// end: every step goes to the chip that was probed.
pub struct FirmwareLoader<'a, B: TofSpi> {
    pub(crate) device: Vl53l8cx<B>,
    plan: FirmwarePlan<'a>,
    written: usize,
}

impl<'a, B: TofSpi> FirmwareLoader<'a, B> {
    pub fn new(device: Vl53l8cx<B>, plan: FirmwarePlan<'a>) -> Self {
        Self { device, plan, written: 0 }
    }

    pub fn written(&self) -> usize {
        self.written
    }

    pub fn is_done(&self) -> bool {
        self.written == self.plan.image.0.len()
    }

    /// Writes up to `max` more bytes, and not past the end of a page. Returns whether all are
    /// written. After an error the next call writes the same bytes again.
    pub fn step(&mut self, max: NonZeroUsize) -> Result<bool, TofError<B::Error>> {
        let page_len = usize::from(self.plan.layout.page_len.get());
        let (page, at) = (self.written / page_len, self.written % page_len);
        let rest = &self.plan.image.0[self.written..];
        if rest.is_empty() {
            return Ok(true);
        }
        let data = &rest[..rest.len().min(max.get()).min(page_len - at)];
        // The plan keeps both in range.
        self.device.write(self.plan.layout.first_page + page as u8, at as u16, data)?;
        self.written += data.len();
        Ok(self.is_done())
    }

    /// Gives the sensor back, for the start routine or to give up. Ask `is_done` first.
    pub fn into_device(self) -> Vl53l8cx<B> {
        self.device
    }
}

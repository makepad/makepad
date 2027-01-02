//! Frame geometry and the checks on the two DMA buffers.

use crate::regs::STRIDE_MAX;

/// A CPU cache line: buffers start and end on one, so that no other data shares a line with them.
const CACHE_LINE: u32 = 64;

/// The size of the image the sensor sends. The VICAP does not scale or crop it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameSize {
    Full1080,
    Hd720,
}

impl FrameSize {
    pub const fn width(self) -> u32 {
        match self {
            Self::Full1080 => 1920,
            Self::Hd720 => 1280,
        }
    }

    pub const fn lines(self) -> u32 {
        match self {
            Self::Full1080 => 1080,
            Self::Hd720 => 720,
        }
    }
}

/// How RAW10 (SRGGB10) pixels are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// One little-endian halfword per pixel, the value in [9:0].
    Raw10In16,
    /// Four pixels in five bytes. The hardware's bit order is not yet known.
    Raw10Packed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferError {
    /// The stride is not a multiple of 8, is below the line's payload or exceeds its register field.
    Stride,
    /// A buffer does not start and end on a 64-byte boundary.
    Misaligned,
    TooSmall,
    OutsideWindow,
    Overlap,
    /// The camera's capture uses another ring's buffers or page table.
    OtherRing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameLayout {
    pub size: FrameSize,
    pub format: PixelFormat,
    /// Bytes from the start of one line to the start of the next.
    pub stride: u32,
}

impl FrameLayout {
    /// Lines that touch, without padding.
    pub const fn unpadded(size: FrameSize, format: PixelFormat) -> Self {
        Self { size, format, stride: Self::payload(size, format) }
    }

    const fn payload(size: FrameSize, format: PixelFormat) -> u32 {
        match format {
            PixelFormat::Raw10In16 => size.width() * 2,
            PixelFormat::Raw10Packed => size.width() * 10 / 8,
        }
    }

    /// Bytes from the first to the last byte of a frame. The last line carries no padding.
    pub fn extent(&self) -> Result<u32, BufferError> {
        let payload = Self::payload(self.size, self.format);
        if self.stride % 8 != 0 || self.stride < payload || self.stride > STRIDE_MAX {
            return Err(BufferError::Stride);
        }
        Ok(self.stride * (self.size.lines() - 1) + payload)
    }
}

/// A range of addresses as the VICAP sees them, that is, before its MMU translates them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaRange {
    pub start: u32,
    pub len: u32,
}

impl DmaRange {
    fn end(self) -> u64 {
        self.start as u64 + self.len as u64
    }

    fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end() <= self.end()
    }

    fn overlaps(self, other: Self) -> bool {
        (self.start as u64) < other.end() && (other.start as u64) < self.end()
    }
}

/// Checks both frame buffers against the layout and the range that encloses all mapped pages.
pub fn check_buffers(layout: &FrameLayout, buffers: &[DmaRange; 2], window: DmaRange) -> Result<(), BufferError> {
    let extent = layout.extent()?;
    if window.end() > 1 << 32 {
        return Err(BufferError::OutsideWindow);
    }
    for buffer in buffers {
        if buffer.start % CACHE_LINE != 0 || buffer.len % CACHE_LINE != 0 {
            return Err(BufferError::Misaligned);
        }
        if buffer.len < extent {
            return Err(BufferError::TooSmall);
        }
        if !window.contains(*buffer) {
            return Err(BufferError::OutsideWindow);
        }
    }
    if buffers[0].overlaps(buffers[1]) {
        return Err(BufferError::Overlap);
    }
    Ok(())
}

//! UIF surfaces, following docs/hw-specs/rpi5-v3d-71-gpu.md §5.5.

use crate::{enums::MemoryFormat, Error, Result};

/// Dimensions in pixels of one 64-byte utile.
pub fn utile_dimensions(cpp: usize) -> Result<(usize, usize)> {
    match cpp {
        1 => Ok((8, 8)),
        2 => Ok((8, 4)),
        4 => Ok((4, 4)),
        8 => Ok((4, 2)),
        16 => Ok((2, 2)),
        _ => Err(Error::InvalidField),
    }
}

/// A level of a strictly UIF surface. Each stripe is four blocks wide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UifLayout {
    width: usize,
    height: usize,
    cpp: usize,
    x_shift: u32,
    y_shift: u32,
    rows: usize,
    xor: bool,
    size: usize,
}

impl UifLayout {
    pub fn new(width: u32, height: u32, cpp: usize, xor: bool) -> Result<Self> {
        let (width, height) = (width as usize, height as usize);
        if width == 0 || height == 0 {
            return Err(Error::InvalidField);
        }
        let (uw, uh) = utile_dimensions(cpp)?;
        let stripes = width.div_ceil(8 * uw);
        let mut rows = height.div_ceil(2 * uh);
        // Keep both halves of every XOR pair in the same stripe, including
        // the final partial group. A lone stripe never flips bit 4.
        if xor && stripes > 1 {
            rows = rows.next_multiple_of(32);
        }
        let size = stripes.checked_mul(rows)
            .and_then(|n| n.checked_mul(1024))
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or(Error::InvalidField)?;
        Ok(Self {
            width, height, cpp, x_shift: uw.trailing_zeros(), y_shift: uh.trailing_zeros(),
            rows, xor, size,
        })
    }

    /// Byte allocation for the complete padded surface.
    pub fn size(&self) -> usize {
        self.size
    }

    pub fn width(&self) -> u32 {
        self.width as u32
    }

    pub fn height(&self) -> u32 {
        self.height as u32
    }

    pub fn cpp(&self) -> usize {
        self.cpp
    }

    pub fn memory_format(&self) -> MemoryFormat {
        if self.xor { MemoryFormat::UifXor } else { MemoryFormat::UifNoXor }
    }

    /// Padded height for the tile load/store packet.
    pub fn height_in_ub(&self) -> u32 {
        self.rows as u32
    }

    /// The texture descriptor has four padding bits. Choose a non-XOR
    /// layout for sampled textures when the additional rows exceed 15.
    pub fn ub_pad(&self) -> u8 {
        (self.rows - self.height.div_ceil(2 << self.y_shift)) as u8
    }

    fn pixel(&self, x: usize, y: usize) -> usize {
        let tx = x >> self.x_shift;
        let ty = y >> self.y_shift;
        let stripe = tx >> 3;
        let mut row = ty >> 1;
        if self.xor && stripe & 1 != 0 {
            row ^= 0x10;
        }
        // Row-major within a stripe, then within the 2x2 group of utiles.
        let block = (stripe * self.rows + row) * 4 + ((tx >> 1) & 3);
        let utile = (ty & 1) * 2 + (tx & 1);
        let col = x & ((1 << self.x_shift) - 1);
        let line = y & ((1 << self.y_shift) - 1);
        block * 256 + utile * 64 + ((line << self.x_shift) + col) * self.cpp
    }

    /// Byte offset of a logical pixel from the aligned surface base.
    pub fn offset(&self, x: u32, y: u32) -> Result<usize> {
        if x as usize >= self.width || y as usize >= self.height {
            return Err(Error::InvalidField);
        }
        Ok(self.pixel(x as usize, y as usize))
    }

    /// Upload `[x, y, width, height]` from a linear slice starting at the
    /// first pixel of the rectangle. Pitch is measured in bytes.
    pub fn upload(&self, tiled: &mut [u8], rect: [u32; 4], linear: &[u8], pitch: usize) -> Result<()> {
        self.spans(rect, pitch, linear.len(), tiled.len(), |t, l, n| {
            tiled[t..t + n].copy_from_slice(&linear[l..l + n]);
        })
    }

    /// Read a rectangle into linear memory, leaving row padding untouched.
    pub fn download(&self, tiled: &[u8], rect: [u32; 4], linear: &mut [u8], pitch: usize) -> Result<()> {
        self.spans(rect, pitch, linear.len(), tiled.len(), |t, l, n| {
            linear[l..l + n].copy_from_slice(&tiled[t..t + n]);
        })
    }

    fn spans(
        &self, rect: [u32; 4], pitch: usize, linear_len: usize, tiled_len: usize,
        mut copy: impl FnMut(usize, usize, usize),
    ) -> Result<()> {
        let [left, top, w, h] = rect.map(|v| v as usize);
        if w == 0 || h == 0 || left >= self.width || top >= self.height
            || w > self.width - left || h > self.height - top || tiled_len < self.size
        {
            return Err(Error::InvalidField);
        }
        let row_bytes = w * self.cpp;
        let end = (h - 1).checked_mul(pitch)
            .and_then(|n| n.checked_add(row_bytes)).ok_or(Error::InvalidField)?;
        if pitch < row_bytes || end > linear_len {
            return Err(Error::InvalidField);
        }

        // Compute one tiled address per touched utile. Horizontal fragments
        // at the edges retain the same stride between successive lines.
        let uw = 1usize << self.x_shift;
        let uh = 1usize << self.y_shift;
        let mut y = top;
        while y < top + h {
            let lines = (uh - (y & (uh - 1))).min(top + h - y);
            let mut x = left;
            while x < left + w {
                let columns = (uw - (x & (uw - 1))).min(left + w - x);
                let t = self.pixel(x, y);
                let l = (y - top) * pitch + (x - left) * self.cpp;
                for i in 0..lines {
                    copy(t + i * uw * self.cpp, l + i * pitch, columns * self.cpp);
                }
                x += columns;
            }
            y += lines;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn utile_block_and_stripe_offsets() {
        for (cpp, w, h) in [(1, 8, 8), (2, 8, 4), (4, 4, 4), (8, 4, 2), (16, 2, 2)] {
            assert_eq!(utile_dimensions(cpp).unwrap(), (w as usize, h as usize));
            let layout = UifLayout::new(16 * w + 1, 6 * h, cpp, false).unwrap();
            assert_eq!(layout.memory_format(), MemoryFormat::UifNoXor);
            assert_eq!(layout.size(), 9216);
            assert_eq!(layout.height_in_ub(), 3);
            assert_eq!(layout.ub_pad(), 0);
            for (x, y, byte) in [
                (0, 0, 0), (1, 1, (w as usize + 1) * cpp),
                (w, 0, 64), (0, h, 128), (w, h, 192),
                (2 * w - 1, 2 * h - 1, 256 - cpp), (2 * w, 0, 256),
                (8 * w - 1, 2 * h - 1, 1024 - cpp), (0, 2 * h, 1024),
                (8 * w, 0, 3072), (16 * w, 0, 6144),
            ] {
                assert_eq!(layout.offset(x, y).unwrap(), byte);
            }
        }
    }

    #[test]
    fn xor_changes_only_odd_stripes_and_stays_within_their_padding() {
        let layout = UifLayout::new(99, 264, 4, true).unwrap();
        assert_eq!(layout.memory_format(), MemoryFormat::UifXor);
        assert_eq!(layout.height_in_ub(), 64);
        assert_eq!(layout.ub_pad(), 31);
        assert_eq!(layout.size(), 262144);
        for (x, y, byte) in [
            (0, 0, 0), (32, 0, 81920), (32, 128, 65536), (32, 256, 114688),
            (64, 0, 131072), (96, 256, 245760),
        ] {
            assert_eq!(layout.offset(x, y).unwrap(), byte);
        }
        assert_eq!(UifLayout::new(32, 1, 4, true).unwrap().size(), 1024);
    }

    #[test]
    fn pitched_round_trip_every_pixel_size() {
        for cpp in [1, 2, 4, 8, 16] {
            let (uw, uh) = utile_dimensions(cpp).unwrap();
            let (w, h) = (uw * 17 + 1, uh * 35 + 1);
            let rect = [0, 0, w as u32, h as u32];
            let pitch = w * cpp + 3;
            let mut input = vec![0x5a; pitch * h - 3];
            for (y, row) in input.chunks_mut(pitch).enumerate() {
                for (i, byte) in row[..w * cpp].iter_mut().enumerate() {
                    *byte = ((i + 17 * y) % 251) as u8;
                }
            }
            for xor in [false, true] {
                let layout = UifLayout::new(rect[2], rect[3], cpp, xor).unwrap();
                let mut tiled = vec![0xff; layout.size()];
                let mut output = vec![0x5a; input.len()];
                layout.upload(&mut tiled, rect, &input, pitch).unwrap();
                layout.download(&tiled, rect, &mut output, pitch).unwrap();
                assert_eq!(output, input);
            }
        }
    }

    #[test]
    fn partial_atlas_update_preserves_neighbours_and_padding() {
        let layout = UifLayout::new(65, 35, 4, true).unwrap();
        let mut tiled = vec![0; layout.size()];
        let rect = [31, 6, 34, 11];
        let mut input = vec![0xf1; 140 * 11];
        for (y, row) in input.chunks_exact_mut(140).enumerate() {
            row[..136].fill(1 + y as u8);
        }
        layout.upload(&mut tiled, rect, &input, 140).unwrap();
        assert_eq!(tiled.iter().filter(|&&b| b != 0).count(), 136 * 11);
        let mut readback = vec![0xf1; 140 * 11];
        layout.download(&tiled, rect, &mut readback, 140).unwrap();
        assert_eq!(readback, input);
        let mut full = vec![0xff; 65 * 35 * 4];
        layout.download(&tiled, [0, 0, 65, 35], &mut full, 65 * 4).unwrap();
        for (y, row) in full.chunks_exact(65 * 4).enumerate() {
            for (x, pixel) in row.chunks_exact(4).enumerate() {
                let value = if x >= 31 && (6..17).contains(&y) { y as u8 - 5 } else { 0 };
                assert_eq!(pixel, &[value; 4]);
            }
        }
    }

    #[test]
    fn invalid_ranges_fail_before_writing() {
        assert!(UifLayout::new(0, 2, 4, false).is_err());
        assert!(UifLayout::new(1, 1, 3, true).is_err());
        assert!(UifLayout::new(u32::MAX, u32::MAX, 16, true).is_err());
        let layout = UifLayout::new(4, 2, 1, false).unwrap();
        assert!(layout.offset(4, 0).is_err());
        assert!(layout.offset(0, 2).is_err());
        let mut tiled = [0; 1024];
        let mut linear = [1; 8];
        let rect = [0, 0, 4, 2];
        for (region, pitch) in [
            ([1, 0, u32::MAX, 2], 4), ([0, 1, 4, 2], 4), ([0, 0, 0, 2], 4),
            (rect, 3), (rect, 5), (rect, usize::MAX),
        ] {
            assert!(layout.upload(&mut tiled, region, &linear, pitch).is_err());
            assert!(layout.download(&tiled, region, &mut linear, pitch).is_err());
        }
        assert!(layout.upload(&mut tiled[..1023], rect, &linear, 4).is_err());
        assert!(layout.download(&tiled, rect, &mut linear[..7], 4).is_err());
        assert_eq!(tiled, [0; 1024]);
        assert_eq!(linear, [1; 8]);
    }
}

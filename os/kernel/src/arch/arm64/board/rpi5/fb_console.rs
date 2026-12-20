//! Write-only boot console for the firmware's simple-framebuffer (§2.8 of
//! docs/hw-specs/rpi5-bcm2712-soc.md). Wrap by line instead of scrolling:
//! scanout is mapped Normal-NC, and reading every row back is expensive.

use makepad_os_boot_font::ATLAS;
use makepad_os_core::{
    abi::PixelFormat,
    boot_splash::{pack_pixel, SplashLayout, COLOR_BG, COLOR_TEXT_FG},
    dtb::DtbFramebuffer,
};

fn palette(format: PixelFormat) -> [[u8; 4]; 16] {
    core::array::from_fn(|coverage| {
        let color = core::array::from_fn(|i| {
            let (bg, fg) = (usize::from(COLOR_BG[i]), usize::from(COLOR_TEXT_FG[i]));
            ((bg * (15 - coverage) + fg * coverage + 7) / 15) as u8
        });
        if format == PixelFormat::Unknown {
            // Validated 16-bit r5g6b5, which has no 32-bit display ABI code.
            let [r, g, b] = color.map(u32::from);
            (((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)).to_le_bytes()
        } else {
            pack_pixel(format, color).to_le_bytes()
        }
    })
}

/// The same 4-bit coverage atlas and line heights as the kernel boot splash.
fn glyph(ch: u8, height: usize) -> (usize, &'static [u8]) {
    let slot = (95 * (height / 16 - 1) + usize::from(ch - b' ')) * 4;
    let entry = u32::from_le_bytes(ATLAS[slot..slot + 4].try_into().unwrap()) as usize;
    (entry & 255, &ATLAS[entry >> 8..])
}

pub struct Console<'a> {
    pixels: &'a mut [u8],
    width: usize,
    stride: usize,
    bytes: usize,
    line_height: usize,
    ink: [[u8; 4]; 16],
    x: usize,
    y: usize,
}

impl<'a> Console<'a> {
    /// Borrow the active scanout until the display is handed to the PAL.
    pub fn new(fb: DtbFramebuffer, pixels: &'a mut [u8]) -> Option<Self> {
        let bytes = match (fb.bpp, fb.format) {
            (16, PixelFormat::Unknown) => 2,
            (32, PixelFormat::Bgrx8888 | PixelFormat::Rgbx8888) => 4,
            _ => return None,
        };
        let (width, stride) = (fb.width as usize, fb.stride_bytes as usize);
        let len = stride.checked_mul(fb.height as usize)?;
        if len as u64 > fb.size || width.checked_mul(bytes)? > stride { return None; }
        let line_height = SplashLayout::compute(fb.width, fb.height).map_or(16, |l| l.text_h as usize);
        if (fb.height as usize) < line_height || (b' '..=b'~').any(|ch| glyph(ch, line_height).0 + 4 > width) {
            return None;
        }
        let mut console = Self {
            pixels: pixels.get_mut(..len)?, width, stride, bytes, line_height,
            ink: palette(fb.format), x: 0, y: 0,
        };
        console.clear(0, fb.height as usize);
        Some(console)
    }

    fn clear(&mut self, top: usize, rows: usize) {
        let start = top * self.stride;
        for row in self.pixels[start..start + rows * self.stride].chunks_exact_mut(self.stride) {
            let visible = &mut row[..self.width * self.bytes];
            if self.bytes == 2 {
                let [lo, hi, ..] = self.ink[0];
                visible.as_chunks_mut::<2>().0.fill([lo, hi]);
            } else {
                visible.as_chunks_mut::<4>().0.fill(self.ink[0]);
            }
        }
    }

    fn newline(&mut self) {
        self.x = 0;
        self.y += self.line_height;
        if self.y + self.line_height > self.pixels.len() / self.stride { self.y = 0; }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let ch = match byte {
                b'\n' => { self.newline(); continue; }
                b'\r' => { self.x = 0; continue; }
                b'\t' => b' ',
                b' '..=b'~' => byte,
                _ => b'?',
            };
            let (advance, mask) = glyph(ch, self.line_height);
            let pitch = advance + 4;
            if self.x + pitch > self.width { self.newline(); }
            if self.x == 0 { self.clear(self.y, self.line_height); }
            for row in 0..self.line_height {
                let start = (self.y + row) * self.stride + self.x * self.bytes;
                for col in 0..pitch {
                    let i = row * pitch + col;
                    let coverage = (mask[i / 2] >> ((i % 2) * 4)) & 15;
                    if coverage == 0 { continue; }
                    let offset = start + col * self.bytes;
                    self.pixels[offset..offset + self.bytes].copy_from_slice(&self.ink[coverage as usize][..self.bytes]);
                }
            }
            self.x += advance;
        }
        // SAFETY: complete scanout writes even when a panic immediately resets the board.
        #[cfg(target_os = "none")]
        unsafe { core::arch::asm!("dsb st", options(nostack, preserves_flags)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn framebuffer(format: PixelFormat, bpp: u32) -> DtbFramebuffer {
        DtbFramebuffer { phys_base: 0, width: 64, height: 32, stride_bytes: 264, size: 264 * 32, format, bpp }
    }

    #[test]
    fn both_channel_orders_and_rgb565_preserve_stride_padding() {
        for (format, bpp, bg) in [
            (PixelFormat::Bgrx8888, 32, [14, 5, 3, 255]),
            (PixelFormat::Rgbx8888, 32, [3, 5, 14, 255]),
            (PixelFormat::Unknown, 16, [0x21, 0, 0, 0]),
        ] {
            let fb = framebuffer(format, bpp);
            let mut pixels = vec![0x5a; fb.size as usize + 8];
            let mut console = Console::new(fb, &mut pixels).unwrap();
            console.write(b"Hi!\n");
            let bytes = (bpp / 8) as usize;
            let mut ink = 0;
            for (i, row) in pixels.chunks_exact(264).enumerate() {
                let (visible, padding) = row.split_at(64 * bytes);
                assert!(padding.iter().all(|&b| b == 0x5a));
                let painted = visible.chunks_exact(bytes).filter(|p| *p != &bg[..bytes]).count();
                if i >= 16 { assert_eq!(painted, 0); }
                ink += painted;
            }
            assert!(ink > 0);
            assert_eq!(pixels[fb.size as usize..], [0x5a; 8]);
        }
    }

    #[test]
    fn wrapping_reuses_one_line_at_a_time() {
        let fb = framebuffer(PixelFormat::Rgbx8888, 32);
        let mut pixels = vec![0; fb.size as usize];
        let mut console = Console::new(fb, &mut pixels).unwrap();
        console.write(b"boot\r\n");
        assert_eq!((console.x, console.y), (0, 16));
        console.write(b"start\n");
        assert_eq!((console.x, console.y), (0, 0));
        console.write(&[b'W'; 64]);
        assert!(console.x <= 64 && console.y < 32);
    }

    #[test]
    fn invalid_geometry_or_unknown_format_never_touches_pixels() {
        let fb = framebuffer(PixelFormat::Bgrx8888, 32);
        let mut pixels = vec![1; fb.size as usize];
        for invalid in [
            DtbFramebuffer { bpp: 16, ..fb }, DtbFramebuffer { format: PixelFormat::Unknown, ..fb },
            DtbFramebuffer { width: 1, ..fb }, DtbFramebuffer { height: 15, ..fb },
            DtbFramebuffer { stride_bytes: 252, ..fb }, DtbFramebuffer { size: fb.size - 1, ..fb },
        ] {
            assert!(Console::new(invalid, &mut pixels).is_none());
        }
        assert!(Console::new(fb, &mut pixels[1..]).is_none());
        assert!(pixels.iter().all(|&b| b == 1));
    }
}

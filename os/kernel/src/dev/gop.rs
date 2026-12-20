//! The boot framebuffer (UEFI GOP, or what the hypervisor handed over), mapped write-combining
//! at `VA_WC_BASE` by the loader: filled rectangles, 8x16 text and, for the self-tests, pixel
//! readback. The kernel console draws on it until the image takes the screen (`console`).

use super::font8x16::{glyph, GLYPH_HEIGHT, GLYPH_WIDTH};
use crate::arch::x86_64::RacyCell;
use core::sync::atomic::{AtomicBool, Ordering};
use makepad_os_core::abi::{BootInfo, FramebufferInfo, PixelFormat, VA_WC_BASE};

#[derive(Clone, Copy)]
pub struct Framebuffer {
    base: *mut u32,
    pub width: u32,
    pub height: u32,
    stride: u32,
    format: PixelFormat,
}

static PRESENT: AtomicBool = AtomicBool::new(false);
/// Written once on the boot core before any other core or thread exists.
static INFO: RacyCell<FramebufferInfo> =
    RacyCell::new(FramebufferInfo { present: 0, format: 0, phys_base: 0, size: 0, width: 0, height: 0, stride_pixels: 0, bpp: 0 });

/// Adopts the loader's framebuffer when it is one this code can draw on (32 bits per pixel).
pub fn init(bi: &BootInfo) {
    let fb = bi.fb;
    let usable = fb.present == 1 && fb.bpp == 32 && fb.stride_pixels >= fb.width && u64::from(fb.stride_pixels) * u64::from(fb.height) * 4 <= fb.size;
    if usable {
        unsafe { *INFO.get() = fb };
        PRESENT.store(true, Ordering::Release);
    }
}

pub fn framebuffer() -> Option<Framebuffer> {
    if !PRESENT.load(Ordering::Acquire) {
        return None;
    }
    let fb = unsafe { *INFO.get() };
    Some(Framebuffer { base: VA_WC_BASE as *mut u32, width: fb.width, height: fb.height, stride: fb.stride_pixels, format: PixelFormat::from_u32(fb.format) })
}

impl Framebuffer {
    /// Blend the boot font's four-bit coverage in framebuffer byte order.
    pub fn ink(fg: u32, bg: u32) -> [u32; 16] {
        core::array::from_fn(|i| {
            let a = i as u32;
            let channel = |shift: u32| {
                let c = ((fg >> shift) & 255) * a + ((bg >> shift) & 255) * (15 - a);
                ((c + 7) / 15) << shift
            };
            channel(0) | channel(8) | channel(16)
        })
    }

    /// The caller clears the line once. Skip transparent coverage so consecutive
    /// glyphs can share the atlas padding without reading write-combining memory.
    pub fn draw_letter(&self, x: u32, y: u32, letter: &Letter, ink: &[u32; 16]) {
        let pitch = letter.advance as usize + 4;
        if x.saturating_add(pitch as u32) > self.width || y.saturating_add(letter.height) > self.height {
            return;
        }
        for row in 0..letter.height as usize {
            let start = (y as usize + row) * self.stride as usize + x as usize;
            for col in 0..pitch {
                let i = row * pitch + col;
                let coverage = (letter.mask[i / 2] >> ((i & 1) * 4)) & 15;
                if coverage != 0 {
                    // SAFETY: this cell fits in the validated framebuffer and stride.
                    unsafe { self.base.add(start + col).write_volatile(ink[coverage as usize]) };
                }
            }
        }
    }

    /// A drawing surface over plain memory, for a self-test that checks what gets drawn.
    ///
    /// # Safety
    /// `base` must point to `stride * height` writable pixels that outlive the value.
    #[cfg(feature = "selftest")]
    pub unsafe fn over(base: *mut u32, width: u32, height: u32, stride: u32) -> Self {
        Self { base, width, height, stride, format: PixelFormat::Bgrx8888 }
    }

    /// The pixel word of an RGB colour in this framebuffer's byte order.
    pub fn pack(&self, r: u8, g: u8, b: u8) -> u32 {
        let (r, g, b) = (u32::from(r), u32::from(g), u32::from(b));
        match self.format {
            PixelFormat::Rgbx8888 => r | g << 8 | b << 16,
            _ => b | g << 8 | r << 16,
        }
    }

    /// The pixel word at `(x, y)` with the unused top byte cleared.
    #[cfg(feature = "selftest")]
    pub fn read_pixel(&self, x: u32, y: u32) -> Option<u32> {
        (x < self.width && y < self.height).then(|| unsafe { self.base.add((y * self.stride + x) as usize).read_volatile() } & 0x00FF_FFFF)
    }

    pub fn fill_rect(&self, x: u32, y: u32, w: u32, h: u32, pixel: u32) {
        let (x1, y1) = (x.saturating_add(w).min(self.width), y.saturating_add(h).min(self.height));
        for row in y..y1 {
            for col in x..x1 {
                unsafe { self.base.add((row as usize * self.stride as usize) + col as usize).write_volatile(pixel) };
            }
        }
    }

    /// Draws one 8x16 character cell with its top-left corner at `(x, y)`. A cell that does
    /// not fit on the surface whole is not drawn. Writes only: the framebuffer is never read.
    pub fn draw_glyph(&self, x: u32, y: u32, ch: u8, fg: u32, bg: u32) {
        let fits = |at: u32, len: usize, limit: u32| at.checked_add(len as u32).is_some_and(|end| end <= limit);
        if !fits(x, GLYPH_WIDTH, self.width) || !fits(y, GLYPH_HEIGHT, self.height) {
            return;
        }
        for (row, bits) in glyph(ch).iter().enumerate() {
            let line = unsafe { self.base.add((y as usize + row) * self.stride as usize + x as usize) };
            for col in 0..GLYPH_WIDTH {
                let pixel = if bits & (0x80 >> col) != 0 { fg } else { bg };
                unsafe { line.add(col).write_volatile(pixel) };
            }
        }
    }

    /// Draws `text` with its top-left corner at `(x, y)`, every font pixel `scale` pixels
    /// square, foreground on background. Returns the x just past the last glyph.
    #[cfg(feature = "selftest")]
    pub fn draw_text(&self, x: u32, y: u32, text: &str, scale: u32, fg: u32, bg: u32) -> u32 {
        let mut pen = x;
        for ch in text.bytes() {
            let rows = glyph(ch);
            for (row, bits) in rows.iter().enumerate() {
                for col in 0..GLYPH_WIDTH {
                    let pixel = if bits & (0x80 >> col) != 0 { fg } else { bg };
                    self.fill_rect(pen + col as u32 * scale, y + row as u32 * scale, scale, scale, pixel);
                }
            }
            pen += GLYPH_WIDTH as u32 * scale;
        }
        pen
    }

    #[cfg(feature = "selftest")]
    pub fn text_height(scale: u32) -> u32 {
        GLYPH_HEIGHT as u32 * scale
    }
}

pub struct Letter {
    pub advance: u32,
    height: u32,
    mask: &'static [u8],
}

impl Letter {
    pub fn new(ch: u8, height: u32) -> Self {
        use makepad_os_boot_font::ATLAS;
        let ch = if ch.is_ascii_graphic() { ch } else { b' ' };
        let slot = 4 * (95 * (height as usize / 16 - 1) + usize::from(ch - b' '));
        let entry = u32::from_le_bytes(ATLAS[slot..slot + 4].try_into().unwrap());
        Self { advance: entry & 255, height, mask: &ATLAS[(entry >> 8) as usize..] }
    }
}

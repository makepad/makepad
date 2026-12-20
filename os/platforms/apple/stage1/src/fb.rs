//! Framebuffer console: clean dark MakepadOS boot banner and 8x16 text, written as aligned
//! volatile 2, 4 or 8-byte stores per the pixel format. With the MMU on the framebuffer is
//! write-back cached and each line is cleaned to the point of coherency; with it off the stores
//! are Device accesses and a `dsb` completes them. Either way every line is on HDMI as soon as
//! it is written.
use crate::arch;
use core::fmt;
use makepad_os_apple_core::apple_silicon::{FbFormat, SimpleFramebuffer};
use makepad_os_core::font8x16::{glyph, GLYPH_HEIGHT, GLYPH_WIDTH};

#[derive(Clone, Copy)]
pub struct Console {
    base: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: FbFormat,
    bpp: u32,
    mmu_on: bool,
    scale: u32,
    x: u32,
    y: u32,
    fg: u64,
    bg: u64,
}

impl Console {
    /// `base` is the address `arch::translate` accepted for the framebuffer's first byte.
    pub fn new(base: usize, fb: &SimpleFramebuffer, mmu_on: bool) -> Self {
        let scale = (fb.height / 1080).clamp(1, 4);
        let format = fb.format;
        Self {
            base,
            width: fb.width,
            height: fb.height,
            stride: fb.stride,
            format,
            bpp: format.bytes_per_pixel(),
            mmu_on,
            scale,
            x: 0,
            y: 0,
            fg: format.pack_opaque_u64(0xD8, 0xE6, 0xEC),
            bg: format.pack_opaque_u64(0x10, 0x17, 0x19),
        }
    }

    pub fn line_height(&self) -> u32 {
        GLYPH_HEIGHT as u32 * self.scale
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn y(&self) -> u32 {
        self.y
    }

    pub fn set_y(&mut self, y: u32) {
        self.x = 0;
        self.y = y;
    }

    pub fn set_color(&mut self, r: u8, g: u8, b: u8) {
        self.fg = self.format.pack_opaque_u64(r, g, b);
    }

    /// One pixel at column `x` of the row at `line`.
    fn pixel(&self, line: usize, x: u32, color: u64) {
        let addr = line + (x * self.bpp) as usize;
        // SAFETY: callers keep `x < width` on a row of the framebuffer `translate` accepted;
        // base and stride are multiples of the pixel size (apple_boot_args checks both).
        unsafe {
            match self.bpp {
                2 => arch::write16(addr, color as u16),
                8 => arch::write64(addr, color),
                _ => arch::write32(addr, color as u32),
            }
        }
    }

    fn row_addr(&self, y: u32) -> usize {
        self.base + y as usize * self.stride as usize
    }

    fn flush_rows(&self, y: u32, rows: u32) {
        let rows = rows.min(self.height.saturating_sub(y));
        if rows == 0 {
        } else if self.mmu_on {
            arch::clean_dcache(self.row_addr(y), rows as usize * self.stride as usize);
        } else {
            arch::dsb();
        }
    }

    pub fn fill(&self, x: u32, y: u32, w: u32, h: u32, color: u64) {
        let (x_end, y_end) = ((x + w).min(self.width), (y + h).min(self.height));
        for row in y..y_end {
            let line = self.row_addr(row);
            for col in x..x_end {
                self.pixel(line, col, color);
            }
        }
        self.flush_rows(y, h);
    }

    /// Clears the native framebuffer to MakepadOS dark slate and draws a clean top accent band.
    pub fn boot_banner(&mut self) {
        self.fill(0, 0, self.width, self.height, self.bg);
        let header_h = (28 * self.scale).min(self.height);
        let header_bg = self.format.pack_opaque_u64(0x18, 0x22, 0x27);
        let accent = self.format.pack_opaque_u64(0xFF, 0x5A, 0x36);
        self.fill(0, 0, self.width, header_h, header_bg);
        let rule_h = (2 * self.scale).min(header_h);
        self.fill(0, header_h.saturating_sub(rule_h), self.width, rule_h, accent);
        let mark_x = (12 * self.scale).min(self.width);
        let mark_y = (7 * self.scale).min(header_h);
        let mark_w = (6 * self.scale).min(self.width.saturating_sub(mark_x));
        let mark_h = (14 * self.scale).min(header_h.saturating_sub(mark_y + rule_h));
        if mark_w > 0 && mark_h > 0 {
            self.fill(mark_x, mark_y, mark_w, mark_h, accent);
        }
        self.x = 0;
        self.y = header_h + 8 * self.scale;
    }

    pub fn banner_y(&self) -> u32 {
        self.height.saturating_sub((8 * self.scale).max(4))
    }

    /// Paints a slim status accent strip along the bottom edge of the display.
    pub fn stage_banner(&self, r: u8, g: u8, b: u8) {
        let y = self.banner_y();
        self.fill(0, y, self.width, self.height - y, self.format.pack_opaque_u64(r, g, b));
    }

    /// Clears the current text line.
    pub fn clear_line(&self) {
        self.fill(0, self.y, self.width, self.line_height(), self.bg);
    }

    fn glyph(&mut self, ch: u8) {
        let cell_w = GLYPH_WIDTH as u32 * self.scale;
        if self.x + cell_w > self.width {
            self.newline();
        }
        if self.y + self.line_height() > self.height {
            return;
        }
        for (gy, bits) in glyph(ch).iter().enumerate() {
            for sy in 0..self.scale {
                let line = self.row_addr(self.y + gy as u32 * self.scale + sy);
                for gx in 0..GLYPH_WIDTH as u32 {
                    let color = if bits & (0x80 >> gx) != 0 { self.fg } else { self.bg };
                    for sx in 0..self.scale {
                        self.pixel(line, self.x + gx * self.scale + sx, color);
                    }
                }
            }
        }
        self.x += cell_w;
    }

    pub fn newline(&mut self) {
        self.flush_rows(self.y, self.line_height());
        self.x = 0;
        self.y += self.line_height();
    }

    pub fn put(&mut self, b: u8) {
        match b {
            b'\n' => self.newline(),
            0x20..=0x7E => self.glyph(b),
            _ => self.glyph(b'?'),
        }
    }

    pub fn flush(&self) {
        self.flush_rows(self.y, self.line_height());
    }
}

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            self.put(b);
        }
        Ok(())
    }
}

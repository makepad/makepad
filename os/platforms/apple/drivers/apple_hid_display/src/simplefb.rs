//! The boot framebuffer: a linear surface iBoot / m1n1 describe in the device tree
//! (`reg`, `width`, `height`, `stride`, `format`).
//!
//! Drawing goes to a back buffer of 0x00RRGGBB words; [`SimpleFb::flush`] converts the damaged
//! rectangle to the surface's format and copies it out. Cost: drawing is O(pixels drawn);
//! a flush is O(damaged pixels), never the whole screen unless all of it changed.

use alloc::vec::Vec;
use makepad_os_core::hal::HalError;

use crate::font;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    X8R8G8B8,
    A8R8G8B8,
    /// 10 bits per channel (`R10G10B10A2`-style word, top two bits unused): Apple's native
    /// format on the internal panels.
    X2R10G10B10,
}

impl PixelFormat {
    /// The device tree's `format` string.
    pub fn from_dt(format: &str) -> Option<Self> {
        match format {
            "x8r8g8b8" => Some(PixelFormat::X8R8G8B8),
            "a8r8g8b8" => Some(PixelFormat::A8R8G8B8),
            "x2r10g10b10" | "r10g10b10a2" => Some(PixelFormat::X2R10G10B10),
            _ => None,
        }
    }

    pub const fn bytes_per_pixel(self) -> usize {
        4
    }

    /// The pixel word for 0x00RRGGBB. 8-bit channels widen to 10 bits by repeating their top
    /// bits, so 0xff becomes 0x3ff (full scale) and 0x00 stays 0.
    pub const fn pack(self, rgb: u32) -> u32 {
        match self {
            PixelFormat::X8R8G8B8 => rgb & 0x00ff_ffff,
            PixelFormat::A8R8G8B8 => 0xff00_0000 | (rgb & 0x00ff_ffff),
            PixelFormat::X2R10G10B10 => {
                let (r, g, b) = ((rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff);
                widen_8_to_10(r) << 20 | widen_8_to_10(g) << 10 | widen_8_to_10(b)
            }
        }
    }

    /// 0x00RRGGBB of a pixel word (10-bit channels keep their top 8 bits).
    pub const fn unpack(self, px: u32) -> u32 {
        match self {
            PixelFormat::X8R8G8B8 | PixelFormat::A8R8G8B8 => px & 0x00ff_ffff,
            PixelFormat::X2R10G10B10 => ((px >> 22) & 0xff) << 16 | ((px >> 12) & 0xff) << 8 | ((px >> 2) & 0xff),
        }
    }
}

const fn widen_8_to_10(c: u32) -> u32 {
    (c << 2) | (c >> 6)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }
    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
    pub fn union(self, o: Rect) -> Rect {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return self;
        }
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        let (x1, y1) = ((self.x + self.w).max(o.x + o.w), (self.y + self.h).max(o.y + o.h));
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }
    /// Clipped to a `w` x `h` surface.
    pub fn clip(self, w: u32, h: u32) -> Rect {
        let x = self.x.min(w);
        let y = self.y.min(h);
        Rect::new(x, y, self.w.min(w - x), self.h.min(h - y))
    }
}

/// The colours of the self-test bars: white, yellow, cyan, green, magenta, red, blue, black.
pub const COLOR_BARS: [u32; 8] = [0xffffff, 0xffff00, 0x00ffff, 0x00ff00, 0xff00ff, 0xff0000, 0x0000ff, 0x000000];

pub struct SimpleFb<'a> {
    front: &'a mut [u8],
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
    back: Vec<u32>,
    damage: Rect,
}

impl<'a> SimpleFb<'a> {
    /// `front` is the mapped surface (`stride * height` bytes at least).
    pub fn new(front: &'a mut [u8], width: u32, height: u32, stride: usize, format: PixelFormat) -> Result<Self, HalError> {
        let row_bytes = (width as usize).checked_mul(format.bytes_per_pixel()).ok_or(HalError::InvalidArg)?;
        let need = stride.checked_mul(height as usize).ok_or(HalError::InvalidArg)?;
        let pixels = (width as usize).checked_mul(height as usize).ok_or(HalError::InvalidArg)?;
        if width == 0 || height == 0 || stride < row_bytes || front.len() < need {
            return Err(HalError::InvalidArg);
        }
        let mut back = Vec::new();
        back.try_reserve_exact(pixels).map_err(|_| HalError::OutOfMemory)?;
        back.resize(pixels, 0);
        Ok(Self { front, width, height, stride, format, back, damage: Rect::new(0, 0, 0, 0) })
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn format(&self) -> PixelFormat {
        self.format
    }
    pub fn damage(&self) -> Rect {
        self.damage
    }

    /// The back buffer's pixel (0x00RRGGBB).
    pub fn pixel(&self, x: u32, y: u32) -> Option<u32> {
        (x < self.width && y < self.height).then(|| self.back[(y * self.width + x) as usize])
    }

    pub fn fill_rect(&mut self, r: Rect, rgb: u32) {
        let r = r.clip(self.width, self.height);
        if r.is_empty() {
            return;
        }
        for y in r.y..r.y + r.h {
            let row = (y * self.width) as usize;
            self.back[row + r.x as usize..row + (r.x + r.w) as usize].fill(rgb);
        }
        self.damage = self.damage.union(r);
    }

    pub fn clear(&mut self, rgb: u32) {
        self.fill_rect(Rect::new(0, 0, self.width, self.height), rgb);
    }

    /// Eight vertical bars across the surface.
    pub fn draw_color_bars(&mut self) {
        let n = COLOR_BARS.len() as u32;
        for (i, &c) in COLOR_BARS.iter().enumerate() {
            let x0 = self.width * i as u32 / n;
            let x1 = self.width * (i as u32 + 1) / n;
            self.fill_rect(Rect::new(x0, 0, x1 - x0, self.height), c);
        }
    }

    /// One character of the built-in 5x7 font in a `scale`-times 6x8 cell at (x, y);
    /// unknown characters draw as a filled box. Returns the cell's width.
    pub fn draw_glyph(&mut self, x: u32, y: u32, ch: char, fg: u32, bg: u32, scale: u32) -> u32 {
        let scale = scale.max(1);
        let rows = font::glyph(ch);
        self.fill_rect(Rect::new(x, y, font::CELL_W * scale, font::CELL_H * scale), bg);
        for (gy, bits) in rows.iter().enumerate() {
            for gx in 0..font::GLYPH_W {
                if bits & (0x10 >> gx) != 0 {
                    self.fill_rect(Rect::new(x + gx * scale, y + gy as u32 * scale, scale, scale), fg);
                }
            }
        }
        font::CELL_W * scale
    }

    pub fn draw_text(&mut self, x: u32, y: u32, text: &str, fg: u32, bg: u32, scale: u32) {
        let mut cx = x;
        for ch in text.chars() {
            cx += self.draw_glyph(cx, y, ch, fg, bg, scale);
        }
    }

    /// Converts and copies the damaged rectangle to the surface; returns it (None when nothing
    /// changed since the last flush).
    pub fn flush(&mut self) -> Option<Rect> {
        let r = self.damage;
        if r.is_empty() {
            return None;
        }
        for y in r.y..r.y + r.h {
            let src = (y * self.width) as usize;
            let dst = y as usize * self.stride;
            for x in r.x..r.x + r.w {
                let at = dst + x as usize * 4;
                self.front[at..at + 4].copy_from_slice(&self.format.pack(self.back[src + x as usize]).to_le_bytes());
            }
        }
        self.damage = Rect::new(0, 0, 0, 0);
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn word(front: &[u8], stride: usize, x: usize, y: usize) -> u32 {
        let at = y * stride + x * 4;
        u32::from_le_bytes(front[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn pixel_packing_of_all_three_formats() {
        assert_eq!(PixelFormat::from_dt("x2r10g10b10"), Some(PixelFormat::X2R10G10B10));
        assert_eq!(PixelFormat::from_dt("a8r8g8b8"), Some(PixelFormat::A8R8G8B8));
        assert_eq!(PixelFormat::from_dt("r5g6b5"), None, "16-bit surfaces are not driven");
        let f = PixelFormat::X2R10G10B10;
        assert_eq!(f.pack(0xffffff), 0x3fff_ffff, "white is full scale in all three 10-bit channels, X bits clear");
        assert_eq!(f.pack(0xff0000), 0x3ff << 20);
        assert_eq!(f.pack(0x00ff00), 0x3ff << 10);
        assert_eq!(f.pack(0x0000ff), 0x3ff);
        assert_eq!(f.pack(0x804020), (0x202 << 20) | (0x101 << 10) | 0x080, "8 -> 10 bits repeats the top bits");
        for rgb in [0x000000, 0x123456, 0xfedcba, 0x80ff01] {
            assert_eq!(f.unpack(f.pack(rgb)), rgb, "{rgb:06x} survives the 10-bit round trip");
        }
        assert_eq!(PixelFormat::X8R8G8B8.pack(0xff12_3456), 0x0012_3456, "X8: top byte clear");
        assert_eq!(PixelFormat::A8R8G8B8.pack(0x123456), 0xff12_3456, "A8: opaque");
    }

    #[test]
    fn damage_tracking_and_flush_with_stride() {
        let (w, h, stride) = (64u32, 16u32, 64 * 4 + 32);
        let mut mem = vec![0u8; stride * h as usize];
        let mut fb = SimpleFb::new(&mut mem, w, h, stride, PixelFormat::X2R10G10B10).unwrap();
        assert_eq!(fb.flush(), None, "nothing drawn, nothing copied");
        fb.fill_rect(Rect::new(2, 3, 4, 2), 0xff0000);
        fb.fill_rect(Rect::new(10, 1, 1, 1), 0x0000ff);
        assert_eq!(fb.damage(), Rect::new(2, 1, 9, 4), "damage is the union");
        assert_eq!(fb.flush(), Some(Rect::new(2, 1, 9, 4)));
        assert_eq!(fb.flush(), None, "flush clears the damage");
        fb.fill_rect(Rect::new(60, 14, 100, 100), 0x00ff00);
        assert_eq!(fb.damage(), Rect::new(60, 14, 4, 2), "drawing is clipped to the surface");
        fb.flush();
        drop(fb);
        assert_eq!(word(&mem, stride, 2, 3), 0x3ff << 20, "red in 10-bit");
        assert_eq!(word(&mem, stride, 10, 1), 0x3ff);
        assert_eq!(word(&mem, stride, 63, 15), 0x3ff << 10);
        assert_eq!(word(&mem, stride, 6, 3), 0, "outside the rectangle");
        assert!(mem[64 * 4..64 * 4 + 32].iter().all(|&b| b == 0), "stride padding is never written");

        let mut small = vec![0u8; 100];
        assert!(SimpleFb::new(&mut small, 10, 10, 40, PixelFormat::X8R8G8B8).is_err(), "a mapping smaller than stride * height is refused");
    }

    #[test]
    fn color_bars_and_glyph_self_test() {
        let (w, h) = (80u32, 24u32);
        let mut mem = vec![0u8; (w * h * 4) as usize];
        let mut fb = SimpleFb::new(&mut mem, w, h, (w * 4) as usize, PixelFormat::A8R8G8B8).unwrap();
        fb.draw_color_bars();
        for (i, &c) in COLOR_BARS.iter().enumerate() {
            assert_eq!(fb.pixel(i as u32 * 10 + 5, 12), Some(c), "bar {i}");
        }
        fb.clear(0);
        let adv = fb.draw_glyph(0, 0, '1', 0xffffff, 0x000000, 2);
        assert_eq!(adv, 12, "a 6-pixel cell at scale 2");
        // '1' has its stem in the middle column (x = 2) on rows 1..=5.
        assert_eq!(fb.pixel(2 * 2, 2 * 3), Some(0xffffff), "the stem is lit");
        assert_eq!(fb.pixel(0, 2 * 6), Some(0xffffff), "the foot spans the cell");
        assert_eq!(fb.pixel(11, 0), Some(0), "the spacing column stays background");
        fb.draw_text(12, 0, "OK", 0x00ff00, 0, 1);
        assert_eq!(fb.pixel(12, 1), Some(0x00ff00), "O's left side");
        fb.flush();
        drop(fb);
        assert_eq!(word(&mem, (w * 4) as usize, 4, 6), 0xffff_ffff, "flushed opaque white");
    }
}

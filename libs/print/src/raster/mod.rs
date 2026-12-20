//! PWG Raster and Apple Raster share row and pixel compression. The producer
//! can render bands in either order, so duplex never needs a second page buffer.
pub(crate) mod pdf;
mod pwg;
mod urf;

use crate::{ColorMode, DuplexMode, PrintError, PrintQuality, PrintTicket, PrinterCapabilities, Result};
use std::io::Write;

pub(crate) const PWG: &str = "image/pwg-raster";
pub(crate) const URF: &str = "image/urf";

pub(crate) struct Layout {
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    channels: usize,
    pages: u32,
    apple: bool,
    back: (bool, bool),
}

impl Layout {
    pub fn new(ticket: &PrintTicket, caps: &PrinterCapabilities, format: &str, pages: u32) -> Result<Self> {
        let apple = format == URF;
        let wanted = if ticket.quality == PrintQuality::High { 600 } else { 300 };
        let flags = || caps.urf.iter().flat_map(|s| s.split(',')).map(str::trim);
        let resolutions = if apple {
            flags().filter_map(|s| s.strip_prefix("RS")).flat_map(|s| s.split('-'))
                .filter_map(|s| s.parse().ok()).collect::<Vec<u32>>()
        } else {
            caps.pwg_resolutions.clone()
        };
        let dpi = resolutions.into_iter().filter(|v| *v > 0)
            .min_by_key(|v| v.abs_diff(wanted)).unwrap_or(wanted);
        let (width, height) = dimensions(ticket, dpi)?;
        let (rgb, gray) = if apple {
            (flags().any(|s| s.eq_ignore_ascii_case("SRGB24")), flags().any(|s| s.eq_ignore_ascii_case("W8")))
        } else {
            (caps.pwg_types.iter().any(|s| s == "srgb_8"), caps.pwg_types.iter().any(|s| s == "sgray_8"))
        };
        if !apple && !caps.pwg_types.is_empty() && !rgb && !gray {
            return Err(PrintError::Invalid("Unsupported PWG color space".into()));
        }
        let color = match ticket.color_mode {
            ColorMode::Auto => caps.color || rgb,
            ColorMode::Color => true,
            ColorMode::Monochrome => false,
        };
        let channels = if (rgb && !gray) || (color && (rgb || !gray)) { 3 } else { 1 };
        let backside = if apple {
            flags().find_map(|s| match s {
                "DM1" => Some("normal"),
                "DM2" => Some("flipped"),
                "DM3" => Some("rotated"),
                "DM4" => Some("manual-tumble"),
                _ => None,
            })
        } else {
            None
        };
        // PWG 5102.4 table 9, in cross-feed / feed order.
        let back = match (ticket.duplex, backside.unwrap_or(&caps.sheet_back)) {
            (DuplexMode::LongEdge, "rotated") | (DuplexMode::ShortEdge, "manual-tumble") => (true, true),
            (DuplexMode::LongEdge, "flipped") => (false, true),
            (DuplexMode::ShortEdge, "flipped") => (true, false),
            _ => (false, false),
        };
        Ok(Self { width, height, dpi, channels, pages, apple, back })
    }

    pub fn start(&self, out: &mut dyn Write) -> Result<()> {
        if self.apple {
            out.write_all(b"UNIRAST\0")?;
            out.write_all(&self.pages.to_be_bytes())?;
        } else {
            out.write_all(b"RaS2")?;
        }
        Ok(())
    }

    pub fn page(
        &self, out: &mut dyn Write, ticket: &PrintTicket, index: usize,
        mut paint: impl FnMut(u32, &mut [u8]) -> Result<()>,
    ) -> Result<()> {
        let flip = if index % 2 == 1 { self.back } else { (false, false) };
        if self.apple {
            out.write_all(&urf::header(self, ticket))?;
        } else {
            out.write_all(&pwg::header(self, ticket, flip))?;
        }
        let mut prev = Vec::new();
        let mut row = Vec::with_capacity(self.width as usize * self.channels);
        let mut encoded = Vec::new();
        let mut repeats = 0u8;
        let mono = self.channels == 1 || ticket.color_mode == ColorMode::Monochrome;
        bands(self.width, self.height, flip.1, |y, band| {
            paint(y, band)?;
            let mut rows = band.chunks_exact_mut(self.width as usize * 3);
            while let Some(src) = if flip.1 { rows.next_back() } else { rows.next() } {
                row.clear();
                if mono {
                    for p in src.chunks_exact(3) {
                        let gray = (2126 * p[0] as u32 + 7152 * p[1] as u32 + 722 * p[2] as u32 + 5000) / 10000;
                        row.extend_from_slice(&[gray as u8; 3][..self.channels]);
                    }
                } else {
                    row.extend_from_slice(src);
                }
                if flip.0 {
                    row.reverse();
                    if self.channels == 3 {
                        for p in row.chunks_exact_mut(3) { p.swap(0, 2); }
                    }
                }
                if repeats < 255 && prev == row {
                    repeats += 1;
                    continue;
                }
                if !prev.is_empty() {
                    pack(out, &mut encoded, &prev, repeats, self.channels, self.apple)?;
                }
                std::mem::swap(&mut row, &mut prev);
                repeats = 0;
            }
            Ok(())
        })?;
        pack(out, &mut encoded, &prev, repeats, self.channels, self.apple)
    }
}

pub(crate) fn dimensions(ticket: &PrintTicket, dpi: u32) -> Result<(u32, u32)> {
    let (w, h) = ticket.points();
    let pixels = |pt: f32| (pt as f64 * dpi as f64 / 72.0).round();
    let (width, height) = (pixels(w), pixels(h));
    // BytesPerLine is a 32-bit field, including for the RGB working space.
    if !(1.0..=(u32::MAX / 3) as f64).contains(&width) || !(1.0..=u32::MAX as f64).contains(&height) {
        return Err(PrintError::Invalid("Invalid raster page dimensions".into()));
    }
    Ok((width as u32, height as u32))
}

pub(crate) fn bands(
    width: u32, height: u32, reverse: bool,
    mut render: impl FnMut(u32, &mut [u8]) -> Result<()>,
) -> Result<()> {
    let stride = width as usize * 3;
    // Keep scratch near half a MiB. A very wide page still gets a full row.
    let rows = height.min((512 * 1024 / stride).max(1) as u32);
    let mut data = Vec::new();
    data.try_reserve_exact(rows as usize * stride)
        .map_err(|_| PrintError::Invalid("Raster row too wide".into()))?;
    let mut done = 0;
    while done < height {
        let n = rows.min(height - done);
        data.resize(stride * n as usize, 255);
        data.fill(255);
        render(if reverse { height - done - n } else { done }, &mut data)?;
        done += n;
    }
    Ok(())
}

fn pack(
    out: &mut dyn Write, encoded: &mut Vec<u8>, row: &[u8],
    repeats: u8, channels: usize, apple: bool,
) -> Result<()> {
    encoded.clear();
    encoded.push(repeats);
    let end = if apple {
        row.chunks_exact(channels).rposition(|p| p.iter().any(|&v| v != 255)).map_or(0, |i| i + 1)
    } else {
        row.len() / channels
    };
    let pixel = |i| &row[i * channels..(i + 1) * channels];
    let mut i = 0;
    while i < end {
        let start = i;
        i += 1;
        if i < end && pixel(i) == pixel(start) {
            while i < end && i - start < 128 && pixel(i) == pixel(start) { i += 1; }
        } else {
            while i < end && i - start < 128 && (i + 1 == end || pixel(i) != pixel(i + 1)) { i += 1; }
        }
        let n = i - start;
        if n == 1 || pixel(start) == pixel(start + 1) {
            encoded.push((n - 1) as u8);
            encoded.extend_from_slice(pixel(start));
        } else {
            encoded.push((257 - n) as u8);
            encoded.extend_from_slice(&row[start * channels..i * channels]);
        }
    }
    if end * channels < row.len() { encoded.push(0x80); }
    out.write_all(encoded)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PaperSize, PrintDocument, RasterPageSource, write_document};
    use std::sync::Arc;

    fn read_be(bytes: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(bytes[offset..offset+4].try_into().unwrap())
    }

    fn unpack(bytes: &[u8], width: usize, height: usize, channels: usize, apple: bool) -> (Vec<u8>, usize) {
        let (mut output, mut pos) = (Vec::new(), 0);
        let stride = width * channels;
        while output.len() < stride * height {
            let count = bytes[pos] as usize + 1;
            pos += 1;
            let mut row = Vec::new();
            while row.len() < stride {
                let n = bytes[pos] as usize;
                pos += 1;
                match n {
                    0..=127 => {
                        for _ in 0..=n { row.extend_from_slice(&bytes[pos..pos + channels]); }
                        pos += channels;
                    }
                    128 => {
                        assert!(apple);
                        row.resize(stride, 255);
                    }
                    _ => {
                        let len = (257 - n) * channels;
                        row.extend_from_slice(&bytes[pos..pos + len]);
                        pos += len;
                    }
                }
            }
            assert_eq!(row.len(), stride);
            for _ in 0..count { output.extend_from_slice(&row); }
        }
        assert_eq!(output.len(), stride * height);
        (output, pos)
    }

    #[test]
    fn run_literal_and_repeat_limits() {
        for channels in [1, 3] {
            for apple in [false, true] {
                let mut row = vec![37; 129 * channels];
                row.extend((0..130 * channels).map(|i| (i % 251) as u8));
                row.extend(vec![255; 270 * channels]);
                let mut data = vec![];
                pack(&mut data, &mut Vec::new(), &row, 255, channels, apple).unwrap();
                assert_eq!(&data[..2], &[255, 127]);
                if apple { assert_eq!(data.last(), Some(&0x80)); }
                let (decoded, used) = unpack(&data, row.len()/channels, 256, channels, apple);
                assert_eq!(data.len(), used);
                assert_eq!(decoded, row.repeat(256));
            }
        }
    }

    struct Swatches;
    impl RasterPageSource for Swatches {
        fn page_count(&self) -> u32 { 2 }
        fn render_rgb(&self, _: u32, width: u32, height: u32, y: u32, band: &mut [u8]) -> Result<()> {
            assert_eq!((width, height, y), (4, 6, 0));
            band[..6].copy_from_slice(&[255, 0, 0, 0, 255, 0]);
            band[69..72].copy_from_slice(&[0, 0, 255]);
            Ok(())
        }
    }

    #[test]
    fn headers_and_duplex_pixels() {
        let doc = PrintDocument::RasterPages(Arc::new(Swatches));
        let caps = PrinterCapabilities {
            pwg_resolutions: vec![1], urf: vec!["RS1".into()], sheet_back: "rotated".into(), color: true,
            ..PrinterCapabilities::default()
        };
        for format in [PWG, URF] {
            for channels in [1, 3] {
                let ticket = PrintTicket {
                    paper: PaperSize::Photo4x6, duplex: DuplexMode::LongEdge,
                    color_mode: if channels == 1 { ColorMode::Monochrome } else { ColorMode::Color },
                    ..PrintTicket::default()
                };
                let mut bytes = vec![];
                write_document(&doc, &ticket, &caps, format, &mut bytes).unwrap();
                let mut pos = if format == URF {
                    assert_eq!(&bytes[..8], b"UNIRAST\0");
                    assert_eq!(read_be(&bytes, 8), 2);
                    12
                } else {
                    assert_eq!(&bytes[..4], b"RaS2");
                    4
                };
                let mut pixels = vec![255; 24 * channels];
                if channels == 3 {
                    pixels[..6].copy_from_slice(&[255, 0, 0, 0, 255, 0]);
                    pixels[69..].copy_from_slice(&[0, 0, 255]);
                } else {
                    pixels[0] = 54;
                    pixels[1] = 182;
                    pixels[23] = 18;
                }
                for side in 0..2 {
                    let header = &bytes[pos..];
                    if format == URF {
                        assert_eq!(&header[..4], &[8 * channels as u8, u8::from(channels == 3), 3, 4]);
                        assert_eq!([12, 16, 20].map(|i| read_be(header, i)), [4, 6, 1]);
                        pos += 32;
                    } else {
                        assert_eq!(&header[..9], b"PwgRaster");
                        assert_eq!([272, 276, 280, 340, 352, 356, 368, 372, 376, 384, 388, 392, 396, 400, 420, 452, 484]
                            .map(|i| read_be(header, i)), [1, 1, 1, 1, 288, 432, 0, 4, 6, 8, channels as u32 * 8,
                                channels as u32 * 4, 0, if channels == 3 { 19 } else { 18 }, channels as u32, 2, 4]);
                        assert_eq!([456, 460].map(|i| read_be(header, i)), [if side == 0 { 1 } else { u32::MAX }; 2]);
                        pos += 1796;
                    }
                    let (decoded, used) = unpack(&bytes[pos..], 4, 6, channels, format == URF);
                    pos += used;
                    assert_eq!(decoded, pixels);
                    pixels = pixels.chunks_exact(channels).rev().flatten().copied().collect();
                }
                assert_eq!(bytes.len(), pos);
            }
        }
    }
}

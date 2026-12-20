//! Inline raster pictures: a `data:image/...;base64,` URL or a host part by content id, sniffed
//! from its own bytes (PNG, JPEG, GIF or WebP only, never SVG), sized from its header before
//! anything is decoded, and decoded within the policy's budgets.

use crate::policy::StaticHtmlPolicy;
use makepad_web_renderer::image_store::{decode_image, DecodedImage};

/// The raster formats a document may show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RasterFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
}

/// The format `bytes` start with, by their signature.
pub fn sniff(bytes: &[u8]) -> Option<RasterFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(RasterFormat::Png)
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(RasterFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(RasterFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(RasterFormat::WebP)
    } else {
        None
    }
}

/// The pixel size a picture's header gives, read without decoding it.
pub fn header_size(format: RasterFormat, b: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32);
    let le16 = |i: usize| Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32);
    let le24 = |i: usize| Some(u32::from_le_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, 0]));
    let be32 = |i: usize| Some(u32::from_be_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, *b.get(i + 3)?]));
    let size = match format {
        RasterFormat::Png => (b.get(12..16)? == b"IHDR").then_some((be32(16)?, be32(20)?))?,
        RasterFormat::Gif => (le16(6)?, le16(8)?),
        RasterFormat::WebP => match b.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" => {
                let bits = u32::from_le_bytes([*b.get(21)?, *b.get(22)?, *b.get(23)?, *b.get(24)?]);
                ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => (le24(24)? + 1, le24(27)? + 1),
            _ => return None,
        },
        RasterFormat::Jpeg => {
            // The first start-of-frame marker holds the size; every other segment is skipped.
            let mut i = 2;
            loop {
                while *b.get(i)? != 0xff {
                    i += 1;
                }
                while *b.get(i)? == 0xff {
                    i += 1;
                }
                let marker = *b.get(i)?;
                i += 1;
                if matches!(marker, 0xd8 | 0x01 | 0xd0..=0xd7) {
                    continue;
                }
                let len = be16(i)? as usize;
                if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                    break (be16(i + 5)?, be16(i + 3)?);
                }
                i += len.max(2);
            }
        }
    };
    (size.0 > 0 && size.1 > 0).then_some(size)
}

/// The encoded bytes of a `data:` URL of a raster type with base64 content, or `None` for any
/// other URL (SVG and text types included).
pub fn data_url_bytes(url: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let rest = url.get(..5).filter(|s| s.eq_ignore_ascii_case("data:")).map(|_| &url[5..])?;
    let comma = rest.find(',')?;
    let (meta, payload) = (rest[..comma].to_ascii_lowercase(), &rest[comma + 1..]);
    let mut parts = meta.split(';').map(str::trim);
    let mime = parts.next()?;
    if !matches!(mime, "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp") || !parts.any(|p| p == "base64") {
        return None;
    }
    // Base64 is four characters for three bytes: a payload past the bound is not decoded.
    if payload.len() / 4 * 3 > max_bytes + 3 {
        return None;
    }
    let packed;
    let input = if payload.bytes().any(|b| b.is_ascii_whitespace()) {
        packed = payload.bytes().filter(|b| !b.is_ascii_whitespace()).collect::<Vec<_>>();
        &packed[..]
    } else {
        payload.as_bytes()
    };
    makepad_base64::base64_decode(input).ok().filter(|bytes| bytes.len() <= max_bytes)
}

/// What a document's pictures have used of the policy so far.
#[derive(Default)]
pub struct ImageBudget {
    pub count: usize,
    pub encoded_bytes: usize,
    pub pixels: u64,
}

/// `bytes` decoded, when they are a raster picture inside every bound of `policy` and of what
/// `budget` has left; the budget is charged for it.
pub fn decode_within(bytes: &[u8], policy: &StaticHtmlPolicy, budget: &mut ImageBudget) -> Option<DecodedImage> {
    if budget.count >= policy.max_inline_images || bytes.len() > policy.max_image_bytes
        || budget.encoded_bytes + bytes.len() > policy.max_total_image_bytes
    {
        return None;
    }
    let format = sniff(bytes)?;
    let (width, height) = header_size(format, bytes)?;
    let pixels = width as u64 * height as u64;
    if width > policy.max_image_dim || height > policy.max_image_dim || budget.pixels + pixels > policy.max_total_image_pixels {
        return None;
    }
    // An orientation tag may turn the decoded picture; it keeps the header's pixel count.
    let image = decode_image(bytes).ok()?;
    if image.width as u64 * image.height as u64 != pixels || image.rgba.len() as u64 != pixels * 4 {
        return None;
    }
    budget.count += 1;
    budget.encoded_bytes += bytes.len();
    budget.pixels += pixels;
    Some(image)
}

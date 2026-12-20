use super::Layout;
use crate::{DuplexMode, PrintTicket};

// PWG 5102.4 §4.3. The header has fixed byte offsets, independent of host ABI.
pub(super) fn header(layout: &Layout, ticket: &PrintTicket, flip: (bool, bool)) -> [u8; 1796] {
    let mut bytes = [0; 1796];
    bytes[..9].copy_from_slice(b"PwgRaster");
    let (width, height) = ticket.points();
    let channels = layout.channels as u32;
    for (offset, value) in [
        (272, u32::from(ticket.duplex != DuplexMode::OneSided)),
        (276, layout.dpi), (280, layout.dpi),
        (340, ticket.copies as u32),
        (352, width.round() as u32), (356, height.round() as u32),
        (368, u32::from(ticket.duplex == DuplexMode::ShortEdge)),
        (372, layout.width), (376, layout.height),
        (384, 8), (388, channels * 8), (392, layout.width * channels),
        (400, if channels == 1 { 18 } else { 19 }), (420, channels),
        (452, layout.pages),
        (456, if flip.0 { u32::MAX } else { 1 }),
        (460, if flip.1 { u32::MAX } else { 1 }),
        (484, ticket.quality.ipp() as u32),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    let media = ticket.paper.keyword();
    if media.len() < 64 && media.is_ascii() {
        bytes[1732..1732 + media.len()].copy_from_slice(media.as_bytes());
    }
    bytes
}

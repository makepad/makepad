use super::Layout;
use crate::{DuplexMode, PrintTicket};

pub(super) fn header(layout: &Layout, ticket: &PrintTicket) -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[0] = layout.channels as u8 * 8;
    bytes[1] = u8::from(layout.channels == 3);
    bytes[2] = match ticket.duplex {
        DuplexMode::OneSided => 1,
        DuplexMode::ShortEdge => 2,
        DuplexMode::LongEdge => 3,
    };
    bytes[3] = ticket.quality.ipp() as u8;
    bytes[12..16].copy_from_slice(&layout.width.to_be_bytes());
    bytes[16..20].copy_from_slice(&layout.height.to_be_bytes());
    bytes[20..24].copy_from_slice(&layout.dpi.to_be_bytes());
    bytes
}

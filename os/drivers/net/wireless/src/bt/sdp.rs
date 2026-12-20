//! The Device ID a Bluetooth device gives: who made it and which product it is, so the host
//! picks its HID decoder (Apple Magic or boot protocol).
//!
//! Two sources, both bounds-checked byte walks:
//! - Extended Inquiry Response and LE advertising data ([`parse_eir_fields`]): the local name
//!   (`0x08` short, `0x09` complete) and the Device ID field (`0x10`).
//! - An SDP client query on PSM 1 (Core spec Vol 3 Part B) for the PnP Information record
//!   (UUID `0x1200`, the Device ID profile): one ServiceSearchAttributeRequest for attributes
//!   `0x0200..=0x0205`, answered by one response ([`did_request`], [`parse_did_response`]).
//!
//! The SDP data elements are walked without recursion, at most [`MAX_DE_DEPTH`] sequences
//! deep, every length checked against the bytes that remain in its sequence; a malformed
//! response is an error, never a panic. Cost: one pass over the response.
#![forbid(unsafe_code)]

use super::pairing::DeviceIdentity;
use alloc::vec::Vec;

pub const SDP_ERROR_RESPONSE: u8 = 0x01;
pub const SDP_SERVICE_SEARCH_ATTRIBUTE_REQUEST: u8 = 0x06;
pub const SDP_SERVICE_SEARCH_ATTRIBUTE_RESPONSE: u8 = 0x07;
/// PnP Information: the Device ID profile's service class.
pub const UUID_PNP_INFORMATION: u16 = 0x1200;
pub const ATTR_VENDOR_ID: u16 = 0x0201;
pub const ATTR_PRODUCT_ID: u16 = 0x0202;
pub const ATTR_VERSION: u16 = 0x0203;
pub const ATTR_VENDOR_ID_SOURCE: u16 = 0x0205;
/// The attribute bytes asked for: one Device ID record is about 40.
pub const MAX_ATTRIBUTE_BYTES: u16 = 256;
/// Sequences nested deeper than this are refused (a Device ID record needs 2).
pub const MAX_DE_DEPTH: usize = 4;

pub const EIR_NAME_SHORT: u8 = 0x08;
pub const EIR_NAME_COMPLETE: u8 = 0x09;
pub const EIR_DEVICE_ID: u8 = 0x10;
pub const EIR_UUID16_SOME: u8 = 0x02;
pub const EIR_UUID16_ALL: u8 = 0x03;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdpError {
    /// Not a ServiceSearchAttributeResponse, or another transaction's.
    Unexpected,
    /// The server answered with an SDP error code.
    Server(u16),
    /// A length that runs past its bytes, an unknown size code or trailing bytes.
    Malformed,
    /// Data element sequences nested deeper than [`MAX_DE_DEPTH`].
    TooDeep,
    /// The answer needs a continuation: more than one record's worth.
    Continuation,
    /// No PnP record with a vendor and product.
    Missing,
}

/// The ServiceSearchAttributeRequest for the PnP Information record, transaction `tid`.
pub fn did_request(tid: u16) -> Vec<u8> {
    let [u0, u1] = UUID_PNP_INFORMATION.to_be_bytes();
    let [m0, m1] = MAX_ATTRIBUTE_BYTES.to_be_bytes();
    let params = [
        0x35, 0x03, 0x19, u0, u1, // ServiceSearchPattern: a sequence of one UUID16
        m0, m1, // MaximumAttributeByteCount
        0x35, 0x05, 0x0A, 0x02, 0x00, 0x02, 0x05, // AttributeIDList: the range 0x0200..=0x0205
        0x00, // no continuation
    ];
    let mut p = Vec::with_capacity(5 + params.len());
    p.push(SDP_SERVICE_SEARCH_ATTRIBUTE_REQUEST);
    p.extend_from_slice(&tid.to_be_bytes());
    p.extend_from_slice(&(params.len() as u16).to_be_bytes());
    p.extend_from_slice(&params);
    p
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

/// A data element's type (`b >> 3`) and where its data lies: `(type, data start, data len)`.
fn de_header(b: &[u8], at: usize) -> Result<(u8, usize, usize), SdpError> {
    let h = *b.get(at).ok_or(SdpError::Malformed)?;
    let (kind, size) = (h >> 3, h & 7);
    let field = |n: usize| -> Result<usize, SdpError> {
        let f = b.get(at + 1..at + 1 + n).ok_or(SdpError::Malformed)?;
        Ok(f.iter().fold(0usize, |v, &x| v << 8 | usize::from(x)))
    };
    Ok(match (kind, size) {
        (0, _) => (0, at + 1, 0), // nil
        (_, 0..=4) => (kind, at + 1, 1 << size),
        (_, 5) => (kind, at + 2, field(1)?),
        (_, 6) => (kind, at + 3, field(2)?),
        (_, _) => (kind, at + 5, field(4)?),
    })
}

/// Walks the data elements of `b` in order with their depth: `(depth, type, data)`, where a
/// sequence or alternative (types 6 and 7) comes with empty data before its contents.
fn walk_de(b: &[u8], mut visit: impl FnMut(usize, u8, &[u8])) -> Result<(), SdpError> {
    let mut ends = [0usize; MAX_DE_DEPTH];
    let (mut depth, mut at) = (0usize, 0usize);
    loop {
        while depth > 0 && at == ends[depth - 1] {
            depth -= 1;
        }
        if at == b.len() && depth == 0 {
            return Ok(());
        }
        let limit = if depth > 0 { ends[depth - 1] } else { b.len() };
        let (kind, start, len) = de_header(b, at)?;
        let end = start.checked_add(len).filter(|&e| e <= limit).ok_or(SdpError::Malformed)?;
        if kind == 6 || kind == 7 {
            if depth == MAX_DE_DEPTH {
                return Err(SdpError::TooDeep);
            }
            visit(depth, kind, &[]);
            ends[depth] = end;
            depth += 1;
            at = start;
        } else {
            visit(depth, kind, &b[start..end]);
            at = end;
        }
    }
}

/// The Device ID from a ServiceSearchAttributeResponse to transaction `tid`.
pub fn parse_did_response(pdu: &[u8], tid: u16) -> Result<DeviceIdentity, SdpError> {
    if pdu.len() < 5 {
        return Err(SdpError::Malformed);
    }
    let (op, params) = (pdu[0], &pdu[5..]);
    if be16(pdu, 1) != tid {
        return Err(SdpError::Unexpected);
    }
    if usize::from(be16(pdu, 3)) != params.len() {
        return Err(SdpError::Malformed);
    }
    match op {
        SDP_ERROR_RESPONSE if params.len() >= 2 => return Err(SdpError::Server(be16(params, 0))),
        SDP_SERVICE_SEARCH_ATTRIBUTE_RESPONSE if params.len() >= 2 => {}
        SDP_SERVICE_SEARCH_ATTRIBUTE_RESPONSE | SDP_ERROR_RESPONSE => return Err(SdpError::Malformed),
        _ => return Err(SdpError::Unexpected),
    }
    let count = usize::from(be16(params, 0));
    let lists = params.get(2..2 + count).ok_or(SdpError::Malformed)?;
    match params.get(2 + count..) {
        Some([0]) => {}
        Some([n, ..]) if *n > 0 => return Err(SdpError::Continuation),
        _ => return Err(SdpError::Malformed),
    }
    // Depth 0: the list of records; 1: one record; 2: its attribute IDs and values in turn.
    let (mut id, mut attr) = (DeviceIdentity::default(), None::<u16>);
    let (mut vendor, mut product) = (false, false);
    walk_de(lists, |depth, kind, data| {
        if depth == 1 {
            attr = None;
        }
        if depth != 2 {
            return;
        }
        let uint16 = (kind == 1 && data.len() == 2).then(|| be16(data, 0));
        match attr.take() {
            None => attr = uint16,
            Some(a) => {
                let Some(v) = uint16 else { return };
                match a {
                    ATTR_VENDOR_ID => (id.vendor_id, vendor) = (v, true),
                    ATTR_PRODUCT_ID => (id.product_id, product) = (v, true),
                    ATTR_VERSION => id.version = v,
                    ATTR_VENDOR_ID_SOURCE => id.vendor_source = v,
                    _ => {}
                }
            }
        }
    })?;
    (vendor && product).then_some(id).ok_or(SdpError::Missing)
}

/// The `(type, data)` structures of EIR or advertising data; a zero length ends them, one
/// running past the data ends the walk.
pub fn eir_structures(mut eir: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    core::iter::from_fn(move || {
        let len = usize::from(*eir.first()?);
        let s = eir.get(1..1 + len).filter(|_| len > 0)?;
        eir = &eir[1 + len..];
        Some((s[0], &s[1..]))
    })
}

/// The local name (complete, else shortened, when valid UTF-8) and the Device ID of EIR or
/// advertising data.
pub fn parse_eir_fields(eir: &[u8]) -> (Option<&str>, Option<DeviceIdentity>) {
    let (mut short, mut complete, mut did) = (None, None, None);
    for (kind, data) in eir_structures(eir) {
        match kind {
            EIR_NAME_SHORT => short = core::str::from_utf8(data).ok(),
            EIR_NAME_COMPLETE => complete = core::str::from_utf8(data).ok(),
            EIR_DEVICE_ID if data.len() >= 8 => {
                let w = |i: usize| u16::from_le_bytes([data[2 * i], data[2 * i + 1]]);
                did = Some(DeviceIdentity { vendor_source: w(0), vendor_id: w(1), product_id: w(2), version: w(3) });
            }
            _ => {}
        }
    }
    (complete.or(short), did)
}

/// Whether EIR or advertising data lists the 16-bit service `uuid`.
pub fn eir_has_uuid16(eir: &[u8], uuid: u16) -> bool {
    eir_structures(eir).any(|(kind, data)| (kind == EIR_UUID16_SOME || kind == EIR_UUID16_ALL) && data.chunks_exact(2).any(|c| u16::from_le_bytes([c[0], c[1]]) == uuid))
}

/// Test helpers shared with the controller tests: a PnP record as a device's SDP server sends it.
#[cfg(test)]
pub(crate) fn did_response(tid: u16, source: u16, vendor: u16, product: u16) -> Vec<u8> {
    let attr = |id: u16, v: u16| [[0x09].as_slice(), &id.to_be_bytes(), &[0x09], &v.to_be_bytes()].concat();
    let mut record = [attr(0x0200, 0x0103), attr(ATTR_VENDOR_ID, vendor), attr(ATTR_PRODUCT_ID, product), attr(ATTR_VERSION, 0x0160)].concat();
    record.extend_from_slice(&[0x09, 0x02, 0x04, 0x28, 0x01]); // PrimaryRecord: true
    record.extend_from_slice(&attr(ATTR_VENDOR_ID_SOURCE, source));
    let lists = [[0x35, record.len() as u8 + 2, 0x35, record.len() as u8].as_slice(), &record].concat();
    let params = [&(lists.len() as u16).to_be_bytes()[..], &lists, &[0]].concat();
    [[SDP_SERVICE_SEARCH_ATTRIBUTE_RESPONSE].as_slice(), &tid.to_be_bytes(), &(params.len() as u16).to_be_bytes(), &params].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdp_did_parses_apple_magic_trackpad_and_rejects_malformed_de() {
        assert_eq!(did_request(7), [0x06, 0, 7, 0, 15, 0x35, 3, 0x19, 0x12, 0x00, 0x01, 0x00, 0x35, 5, 0x0A, 0x02, 0x00, 0x02, 0x05, 0x00]);
        // Magic Trackpad 2 over Bluetooth (Bluetooth SIG vendor 0x004C) and the USB-C one (USB 0x05AC).
        let tp2 = did_response(7, 0x0001, 0x004C, 0x0265);
        assert_eq!(parse_did_response(&tp2, 7), Ok(DeviceIdentity { vendor_source: 1, vendor_id: 0x004C, product_id: 0x0265, version: 0x0160 }));
        let usbc = parse_did_response(&did_response(9, 0x0002, 0x05AC, 0x0324), 9).unwrap();
        assert_eq!((usbc.vendor_source, usbc.vendor_id, usbc.product_id), (2, 0x05AC, 0x0324));
        assert_eq!(parse_did_response(&tp2, 8), Err(SdpError::Unexpected), "another transaction's answer");

        // Hostile answers: every truncation, a length past its sequence, deep nesting, an error
        // PDU, a continuation and a record without a product. No panic, no identity.
        for cut in 0..tp2.len() {
            let mut t = tp2[..cut].to_vec();
            if t.len() >= 5 {
                let n = (t.len() - 5) as u16;
                t[3..5].copy_from_slice(&n.to_be_bytes()); // consistent outer length, cut inside
            }
            assert!(parse_did_response(&t, 7).is_err(), "cut at {cut}");
        }
        let mut long = tp2.clone();
        long[10] += 1; // the record claims one byte more than the list holds
        assert_eq!(parse_did_response(&long, 7), Err(SdpError::Malformed));
        let nest = |levels: usize| {
            let mut de = [0x09, 0x00, 0x01].to_vec();
            for _ in 0..levels {
                de = [[0x36].as_slice(), &(de.len() as u16).to_be_bytes(), &de].concat();
            }
            let params = [&(de.len() as u16).to_be_bytes()[..], &de, &[0]].concat();
            [[0x07, 0, 1].as_slice(), &(params.len() as u16).to_be_bytes(), &params].concat()
        };
        assert_eq!(parse_did_response(&nest(4), 1), Err(SdpError::Missing), "4 levels walk, but hold no record");
        assert_eq!(parse_did_response(&nest(5), 1), Err(SdpError::TooDeep));
        assert_eq!(parse_did_response(&nest(200), 1), Err(SdpError::TooDeep), "no recursion to exhaust");
        assert_eq!(parse_did_response(&[0x01, 0, 7, 0, 2, 0, 3], 7), Err(SdpError::Server(3)));
        let mut cont = tp2.clone();
        *cont.last_mut().unwrap() = 2;
        cont.extend_from_slice(&[0xAB, 0xCD]);
        let n = (cont.len() - 5) as u16;
        cont[3..5].copy_from_slice(&n.to_be_bytes());
        assert_eq!(parse_did_response(&cont, 7), Err(SdpError::Continuation));
        let mut no_product = tp2.clone();
        let at = no_product.windows(3).position(|w| w == [0x09, 0x02, 0x02]).unwrap();
        no_product[at + 2] = 0x22; // attribute 0x0222 instead of ProductID
        assert_eq!(parse_did_response(&no_product, 7), Err(SdpError::Missing));
        assert_eq!(de_header(&[0x0F], 0), Err(SdpError::Malformed), "a 4-byte length field that is missing");

        // EIR: the complete name over the short one, the Device ID field, UUID lists; a structure
        // running past the data ends the walk.
        let eir = [
            &[6, EIR_NAME_SHORT, b'M', b'a', b'g', b'i', b'c'][..],
            &[15, EIR_NAME_COMPLETE][..], b"Magic Trackpad",
            &[9, EIR_DEVICE_ID, 1, 0, 0x4C, 0, 0x65, 0x02, 0x60, 0x01],
            &[3, EIR_UUID16_ALL, 0x24, 0x11],
            &[0, 0xFF, 0xFF],
        ]
        .concat();
        let (name, did) = parse_eir_fields(&eir);
        assert_eq!((name, did), (Some("Magic Trackpad"), Some(DeviceIdentity { vendor_source: 1, vendor_id: 0x004C, product_id: 0x0265, version: 0x0160 })));
        assert!(eir_has_uuid16(&eir, 0x1124) && !eir_has_uuid16(&eir, 0x1812));
        assert_eq!(parse_eir_fields(&[30, EIR_NAME_COMPLETE, b'x']), (None, None), "a structure past the end");
        assert_eq!(parse_eir_fields(&[3, EIR_NAME_COMPLETE, 0xFF, 0xFE]).0, None, "a name that is not UTF-8");
    }
}

//! The card information structure: a chain of tuples in function 0.
//!
//! Every byte comes from the card. An address is checked before it is read, and a field of a
//! tuple too short to hold it stays `None`.
#![forbid(unsafe_code)]

use super::SdioError;

/// The CIS area of function 0, both ends included.
pub const CIS_START: u32 = 0x1000;
pub const CIS_END: u32 = 0x1_7FFF;

/// The function code of an SDIO card.
pub const FUNCID_SDIO: u8 = 0x0C;

const CISTPL_NULL: u8 = 0x00;
const CISTPL_MANFID: u8 = 0x20;
const CISTPL_FUNCID: u8 = 0x21;
const CISTPL_FUNCE: u8 = 0x22;
const CISTPL_END: u8 = 0xFF;
/// The length that marks the last tuple.
const LINK_LAST: u8 = 0xFF;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CisError {
    /// The CIS pointer lies outside the CIS area.
    Pointer(u32),
    /// The tuple at this address leaves the CIS area.
    OutOfRange(u32),
}

/// Whose CIS it is: the two give the FUNCE tuple different layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CisKind {
    Common,
    Function,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManfId {
    pub vendor: u16,
    pub device: u16,
}

/// The fields of one CIS; `None` where the card gives none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cis {
    pub manfid: Option<ManfId>,
    /// [`FUNCID_SDIO`] on a conforming card.
    pub function_code: Option<u8>,
    /// The largest block, of function 0 in the common CIS.
    pub max_block_size: Option<u16>,
    /// The highest speed code. Common CIS only.
    pub max_speed_code: Option<u8>,
    /// How long the function may take to become ready. Function CIS only.
    pub enable_timeout_ms: Option<u32>,
}

const _: () = assert!(core::mem::size_of::<Cis>() <= 32 && !core::mem::needs_drop::<Cis>());

/// Walks the chain at `pointer`. `read` fetches one byte of function 0 and is only called for
/// addresses inside the CIS area, at most once each: every step moves towards its end.
///
/// Where a tuple repeats, the later one counts and leaves nothing of the earlier. One too short
/// for its first field is skipped.
pub fn parse_cis(kind: CisKind, pointer: u32, read: &mut dyn FnMut(u32) -> Result<u8, SdioError>) -> Result<Cis, SdioError> {
    if !(CIS_START..=CIS_END).contains(&pointer) {
        return Err(CisError::Pointer(pointer).into());
    }
    let mut cis = Cis::default();
    let mut tuple = pointer;
    loop {
        if tuple > CIS_END {
            return Err(CisError::OutOfRange(tuple).into());
        }
        let code = read(tuple)?;
        match code {
            CISTPL_END => return Ok(cis),
            CISTPL_NULL => {
                tuple += 1;
                continue;
            }
            _ => {}
        }
        if tuple + 1 > CIS_END {
            return Err(CisError::OutOfRange(tuple).into());
        }
        let link = read(tuple + 1)?;
        let body = tuple + 2;
        let room = CIS_END + 1 - body;
        let is_last = link == LINK_LAST;
        // The last tuple may claim more than there is: what lies inside the area counts.
        let len = if is_last { room.min(link as u32) } else { link as u32 };
        if len > room {
            return Err(CisError::OutOfRange(tuple).into());
        }
        parse_tuple(kind, code, body, len, read, &mut cis)?;
        if is_last {
            return Ok(cis);
        }
        tuple = body + len;
    }
}

/// Takes the wanted fields of one tuple whose `len` body bytes at `body` are all in range.
fn parse_tuple(kind: CisKind, code: u8, body: u32, len: u32, read: &mut dyn FnMut(u32) -> Result<u8, SdioError>, cis: &mut Cis) -> Result<(), SdioError> {
    match (code, kind) {
        (CISTPL_MANFID, _) if len >= 4 => cis.manfid = Some(ManfId { vendor: read_u16(read, body)?, device: read_u16(read, body + 2)? }),
        (CISTPL_FUNCID, _) if len >= 1 => cis.function_code = Some(read(body)?),
        (CISTPL_FUNCE, CisKind::Common) if len >= 4 => {
            if read(body)? == 0 {
                cis.max_block_size = Some(read_u16(read, body + 1)?);
                cis.max_speed_code = Some(read(body + 3)?);
            }
        }
        (CISTPL_FUNCE, CisKind::Function) if len >= 14 => {
            if read(body)? == 1 {
                cis.max_block_size = Some(read_u16(read, body + 12)?);
                cis.enable_timeout_ms = if len >= 30 { Some(read_u16(read, body + 28)? as u32 * 10) } else { None };
            }
        }
        _ => {}
    }
    Ok(())
}

fn read_u16(read: &mut dyn FnMut(u32) -> Result<u8, SdioError>, address: u32) -> Result<u16, SdioError> {
    Ok(u16::from_le_bytes([read(address)?, read(address + 1)?]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses `bytes` placed at `at`, with 0xAA all around; a read outside the CIS area fails.
    fn parse_at(kind: CisKind, at: u32, bytes: &[u8]) -> Result<Cis, SdioError> {
        parse_cis(kind, at, &mut |a| {
            assert!((CIS_START..=CIS_END).contains(&a), "read at {a:#x}");
            Ok(a.checked_sub(at).and_then(|i| bytes.get(i as usize)).copied().unwrap_or(0xAA))
        })
    }

    fn parse(kind: CisKind, bytes: &[u8]) -> Cis {
        parse_at(kind, 0x2000, bytes).unwrap()
    }

    /// A FUNCE body of type 1 with `len` bytes, block size 0x0200 and timeout 0x0064.
    fn function_funce(len: u8) -> std::vec::Vec<u8> {
        let mut t = std::vec![0u8; len as usize + 2];
        (t[0], t[1], t[2]) = (0x22, len, 1);
        for (offset, value) in [(13, 2), (28, 0x64)] {
            if offset < len as usize {
                t[2 + offset] = value;
            }
        }
        t.push(0xFF);
        t
    }

    const MANFID: [u8; 6] = [0x20, 4, 0x97, 0x02, 0x34, 0x12];
    const ID: Option<ManfId> = Some(ManfId { vendor: 0x0297, device: 0x1234 });

    #[test]
    fn common_and_function_tuples_give_their_fields() {
        let mut chain = std::vec![0x00, 0x00];
        chain.extend(MANFID);
        chain.extend([0x80, 3, 0x20, 4, 9]); // a vendor tuple, skipped whole
        chain.extend([0x00, 0x21, 2, 0x0C, 0, 0x22, 4, 0, 0x00, 0x02, 0x32, 0xFF]);
        chain.extend([0x20, 4, 1, 1, 1, 1]); // beyond the end
        let cis = parse(CisKind::Common, &chain);
        assert_eq!(cis, Cis { manfid: ID, function_code: Some(FUNCID_SDIO), max_block_size: Some(512), max_speed_code: Some(0x32), enable_timeout_ms: None });
        // A type 0 FUNCE says nothing about a function, nor a type 1 about the card.
        assert_eq!(parse(CisKind::Function, &chain).max_block_size, None);
        assert_eq!(parse(CisKind::Common, &function_funce(42)), Cis::default());
        let cis = parse(CisKind::Function, &function_funce(42));
        assert_eq!((cis.max_block_size, cis.enable_timeout_ms), (Some(512), Some(1000)));
    }

    #[test]
    fn a_short_tuple_leaves_its_field_absent() {
        assert_eq!(parse(CisKind::Common, &[0x20, 3, 0x97, 0x02, 0x34, 0xFF]).manfid, None);
        assert_eq!(parse(CisKind::Common, &[0x20, 0, 0xFF]).manfid, None);
        assert_eq!(parse(CisKind::Common, &[0x21, 0, 0xFF]).function_code, None);
        assert_eq!(parse(CisKind::Common, &[0x21, 1, 0x0C, 0xFF]).function_code, Some(0x0C));
        assert_eq!(parse(CisKind::Common, &[0x22, 3, 0, 0, 2, 0xFF]), Cis::default());
        for (len, block, timeout) in [(13, None, None), (14, Some(512), None), (29, Some(512), None), (30, Some(512), Some(1000))] {
            let cis = parse(CisKind::Function, &function_funce(len));
            assert_eq!((cis.max_block_size, cis.enable_timeout_ms), (block, timeout), "length {len}");
        }
    }

    #[test]
    fn a_repeated_function_tuple_replaces_the_earlier_one() {
        let chain = |lens: [u8; 2]| {
            let mut first = function_funce(lens[0]);
            first.pop();
            parse(CisKind::Function, &[first, function_funce(lens[1])].concat())
        };
        for (lens, block, timeout) in [([42, 14], Some(512), None), ([14, 42], Some(512), Some(1000)), ([42, 13], Some(512), Some(1000))] {
            let cis = chain(lens);
            assert_eq!((cis.max_block_size, cis.enable_timeout_ms), (block, timeout), "{lens:?}");
        }
    }

    #[test]
    fn a_length_of_ff_ends_the_walk_after_its_tuple() {
        // The bytes after the fields look like a second MANFID, inside the body and at its end.
        let mut chain = std::vec![0x20, 0xFF, 0x97, 0x02, 0x34, 0x12];
        chain.resize(2 + 255, 0x20);
        chain.extend([0x20, 4, 1, 1, 1, 1, 0xFF]);
        assert_eq!(parse(CisKind::Common, &chain).manfid, ID);

        // Cut off by the end of the area: the fields inside it still count.
        assert_eq!(parse_at(CisKind::Common, CIS_END - 5, &[0x20, 0xFF, 0x97, 0x02, 0x34, 0x12]).unwrap().manfid, ID);
        assert_eq!(parse_at(CisKind::Common, CIS_END - 4, &[0x20, 0xFF, 0x97, 0x02, 0x34]).unwrap().manfid, None);
        assert_eq!(parse_at(CisKind::Common, CIS_END - 1, &[0x20, 0xFF]).unwrap(), Cis::default());
    }

    #[test]
    fn nothing_outside_the_area_is_read() {
        for pointer in [0, 0xFFF, CIS_END + 1, 0xFF_FFFF, u32::MAX] {
            assert_eq!(parse_at(CisKind::Common, pointer, &[0xFF]), Err(CisError::Pointer(pointer).into()));
        }
        assert_eq!(parse_at(CisKind::Common, CIS_START, &[0xFF]), Ok(Cis::default()));
        assert_eq!(parse_at(CisKind::Common, CIS_END, &[0xFF]), Ok(Cis::default()));

        // A whole tuple may touch the last byte, but then the chain has no end inside the area.
        let past = |e: u32| Err(CisError::OutOfRange(e).into());
        assert_eq!(parse_at(CisKind::Common, CIS_END - 5, &MANFID), past(CIS_END + 1));
        assert_eq!(parse_at(CisKind::Common, CIS_END - 4, &MANFID[..5]), past(CIS_END - 4), "the body crosses the end");
        assert_eq!(parse_at(CisKind::Common, CIS_END - 1, &[0x80, 0xFE]), past(CIS_END - 1));
        assert_eq!(parse_at(CisKind::Common, CIS_END, &[0x20]), past(CIS_END), "no room for the length");
        assert_eq!(parse_at(CisKind::Common, CIS_END, &[0x00]), past(CIS_END + 1));
    }

    #[test]
    fn only_the_end_of_the_area_limits_a_chain() {
        let mut reads = 0;
        let r = parse_cis(CisKind::Common, CIS_START, &mut |_| {
            reads += 1;
            Ok(0)
        });
        assert_eq!((r, reads), (Err(CisError::OutOfRange(CIS_END + 1).into()), CIS_END + 1 - CIS_START));
        let fillers = std::vec![0u8; 5000];
        assert_eq!(parse(CisKind::Common, &[&fillers[..], &MANFID, &[0xFF]].concat()).manfid, ID);
    }

    #[test]
    fn a_read_error_ends_the_walk() {
        let e = SdioError::Command { index: 52, error: super::super::HostError::Crc };
        for failing in 0..6 {
            let r = parse_cis(CisKind::Common, CIS_START, &mut |a| if a == CIS_START + failing { Err(e) } else { Ok(MANFID[(a - CIS_START) as usize]) });
            assert_eq!(r, Err(e), "byte {failing}");
        }
    }

    #[test]
    fn random_memory_never_escapes_the_area() {
        let mut seed = 0x9E37_79B9u32;
        for round in 0..4000u32 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            // Half of the chains start close to the end of the area.
            let pointer = if round % 2 == 0 { CIS_START + seed % (CIS_END - CIS_START + 1) } else { CIS_END - seed % 600 };
            let kind = if round % 4 < 2 { CisKind::Common } else { CisKind::Function };
            let mut reads = 0u32;
            let _ = parse_cis(kind, pointer, &mut |a| {
                assert!((pointer..=CIS_END).contains(&a), "seed {seed:#x} read {a:#x}");
                reads += 1;
                let h = (a ^ seed).wrapping_mul(0x9E37_79B1);
                // Known codes and small lengths come up often.
                Ok(match h >> 29 {
                    0 => 0x20,
                    1 => 0x21,
                    2 => 0x22,
                    3 | 4 => (h >> 8) as u8 & 0x1F,
                    _ => (h >> 16) as u8,
                })
            });
            assert!(reads <= CIS_END + 1 - pointer, "seed {seed:#x}: {reads} reads");
        }
    }
}

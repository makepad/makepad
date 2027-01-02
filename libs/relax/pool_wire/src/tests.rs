//! G0: known-byte vectors and adversarial input for every codec in the crate. Malformed bytes
//! must come back as errors, never as panics or wrapped values.

use crate::*;
use alloc::vec::Vec;
use core::cmp::Ordering;

fn tuple(generation: u64, id: u8, root_len: u64, sha: u8) -> GenTuple {
    GenTuple { generation, index_id: FileId16([id; 16]), root_len, root_sha256: Digest32([sha; 32]) }
}

fn golden_selector() -> SelectorV2 {
    SelectorV2::new(tuple(7, 0x11, 0x1234, 0xab), Some(tuple(6, 0x22, 0x0fff, 0xcd))).unwrap()
}

/// The selector's bytes laid out field by field, independently of the encoder.
fn golden_selector_bytes(with_previous: bool, crc: u32) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"MKPJIT02");
    b.extend_from_slice(&2u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&7u64.to_le_bytes());
    b.extend_from_slice(&[0x11; 16]);
    b.extend_from_slice(&0x1234u64.to_le_bytes());
    b.extend_from_slice(&[0xab; 32]);
    if with_previous {
        b.extend_from_slice(&6u64.to_le_bytes());
        b.extend_from_slice(&[0x22; 16]);
        b.extend_from_slice(&0x0fffu64.to_le_bytes());
        b.extend_from_slice(&[0xcd; 32]);
    } else {
        b.extend_from_slice(&[0; 64]);
    }
    b.extend_from_slice(&[0; 44]);
    b.extend_from_slice(&crc.to_le_bytes());
    b
}

/// Rewrites the checksum so a test reaches the field check behind it.
fn reseal(b: &mut [u8; SELECTOR_LEN]) {
    let crc = crc32_ieee(&b[..188]);
    b[188..].copy_from_slice(&crc.to_le_bytes());
}

fn resealed(f: impl FnOnce(&mut [u8; SELECTOR_LEN])) -> Result<SelectorV2, WireError> {
    let mut b = golden_selector().encode().unwrap();
    f(&mut b);
    reseal(&mut b);
    SelectorV2::decode(&b)
}

/// A deterministic generator for mutation cases (xorshift64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

// ------------------------------------------------------------ codec

#[test]
fn crc32_matches_the_ieee_check_value_and_chains() {
    assert_eq!(crc32_ieee(b"123456789"), 0xcbf4_3926);
    assert_eq!(crc32_ieee(b""), 0);
    assert_eq!(crc32_ieee_update(crc32_ieee(b"12345"), b"6789"), 0xcbf4_3926);
    let bytes: [u8; 257] = core::array::from_fn(|i| (i as u8).wrapping_mul(123));
    for skip in 0..8 {
        let mut serial = 0x9231_04ab;
        for i in skip..bytes.len() {
            serial = crc32_ieee_update(serial, &bytes[i..=i]);
            assert_eq!(crc32_ieee_update(0x9231_04ab, &bytes[skip..=i]), serial);
        }
    }
}

#[test]
fn reader_refuses_short_input_without_moving() {
    let mut r = WireReader::new(&[1, 2, 3]);
    assert_eq!(r.u32(), Err(WireError::Truncated { at: 0, need: 4 }));
    assert_eq!(r.position(), 0);
    assert_eq!(r.u16(), Ok(0x0201));
    assert_eq!(r.take(usize::MAX), Err(WireError::Truncated { at: 2, need: usize::MAX }));
    assert_eq!(r.clone().finish(), Err(WireError::Trailing { at: 2, left: 1 }));
    assert_eq!(r.u8(), Ok(3));
    assert_eq!(r.finish(), Ok(()));

    let mut z = WireReader::new(&[0, 0, 9, 0]);
    assert_eq!(z.zeros(4, "pad"), Err(WireError::Reserved { field: "pad" }));
    assert_eq!(z.position(), 0);
    assert_eq!(z.zeros(2, "pad"), Ok(()));
}

#[test]
fn writers_refuse_overflow_and_short_output() {
    let mut buf = [0u8; 5];
    let mut w = SliceWriter::new(&mut buf);
    w.put_u32(0x0403_0201).unwrap();
    assert_eq!(w.put_u16(7), Err(WireError::NoRoom { at: 4, need: 2 }));
    assert_eq!(w.written(), &[1, 2, 3, 4]);
    assert_eq!(w.finish(), Err(WireError::Trailing { at: 4, left: 1 }));

    let mut v: Vec<u8> = Vec::new();
    v.put_i64(-2).unwrap();
    v.put_zeros(70).unwrap();
    assert_eq!(v.len(), 78);
    assert_eq!(&v[..8], &[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
}

#[test]
fn checked_helpers_refuse_wrapping() {
    assert_eq!(checked_range(10, 5, 15, "r"), Ok(15));
    assert_eq!(checked_range(10, 6, 15, "r"), Err(WireError::OutOfBounds { field: "r" }));
    assert_eq!(checked_range(u64::MAX, 1, u64::MAX, "r"), Err(WireError::Overflow { field: "r" }));
    assert_eq!(checked_mul(u64::MAX / 72 + 1, 72, "m"), Err(WireError::Overflow { field: "m" }));
    assert_eq!(align_up(13, 8, "a"), Ok(16));
    assert_eq!(align_up(16, 8, "a"), Ok(16));
    assert_eq!(align_up(1, 12, "a"), Err(WireError::Invalid { field: "a" }));
    assert_eq!(align_up(1, 0, "a"), Err(WireError::Invalid { field: "a" }));
    assert_eq!(align_up(u64::MAX - 2, 8, "a"), Err(WireError::Overflow { field: "a" }));
    assert_eq!(to_usize(7, "u"), Ok(7));
}

// ------------------------------------------------------------ selector

#[test]
fn selector_golden_bytes() {
    let s = golden_selector();
    let bytes = s.encode().unwrap();
    assert_eq!(bytes.as_slice(), golden_selector_bytes(true, 0x9d98_0b87).as_slice());
    assert_eq!(SelectorV2::decode(&bytes), Ok(s));

    let only = SelectorV2::new(s.current, None).unwrap();
    let bytes = only.encode().unwrap();
    assert_eq!(bytes.as_slice(), golden_selector_bytes(false, 0x36a3_d5fe).as_slice());
    assert_eq!(SelectorV2::decode(&bytes), Ok(only));
}

#[test]
fn selector_every_bit_flip_is_refused() {
    let good = golden_selector().encode().unwrap();
    for i in 0..SELECTOR_LEN {
        for bit in 0..8 {
            let mut b = good;
            b[i] ^= 1 << bit;
            assert!(SelectorV2::decode(&b).is_err(), "byte {i} bit {bit}");
        }
    }
}

#[test]
fn selector_checksum_and_length() {
    let mut b = golden_selector().encode().unwrap();
    b[188] ^= 0xff;
    assert!(matches!(SelectorV2::decode(&b), Err(WireError::BadChecksum { .. })));
    let good = golden_selector().encode().unwrap();
    assert_eq!(SelectorV2::decode(&good[..191]), Err(WireError::Truncated { at: 191, need: 1 }));
    let mut long = good.to_vec();
    long.push(0);
    assert_eq!(SelectorV2::decode(&long), Err(WireError::Trailing { at: 192, left: 1 }));
    assert_eq!(SelectorV2::decode(&[]), Err(WireError::Truncated { at: 0, need: 192 }));
    assert!(SelectorV2::decode(&[0; SELECTOR_LEN]).is_err(), "an all-zero selector is no selector");
}

#[test]
fn selector_header_fields_are_checked_behind_a_valid_checksum() {
    assert_eq!(resealed(|b| b[0] = b'X'), Err(WireError::BadMagic { found: *b"XKPJIT02" }));
    assert_eq!(resealed(|b| b[..8].copy_from_slice(b"MKPJIT01")), Err(WireError::BadMagic { found: *b"MKPJIT01" }));
    assert_eq!(resealed(|b| b[8] = 1), Err(WireError::BadVersion { found: 1 }));
    assert_eq!(resealed(|b| b[11] = 1), Err(WireError::BadVersion { found: 0x0100_0002 }));
    for byte in 12..16 {
        assert_eq!(resealed(|b| b[byte] = 0x80), Err(WireError::Reserved { field: "selector flags" }));
    }
    for byte in 144..188 {
        assert_eq!(resealed(|b| b[byte] = 1), Err(WireError::Reserved { field: "selector reserved bytes" }), "reserved byte {byte}");
    }
}

#[test]
fn selector_tuples_are_checked_behind_a_valid_checksum() {
    let current = Err(WireError::Invalid { field: "current generation" });
    let previous = Err(WireError::Invalid { field: "previous generation" });
    // current: zero generation, zero index identity, zero root length
    assert_eq!(resealed(|b| b[16..24].fill(0)), current);
    assert_eq!(resealed(|b| b[24..40].fill(0)), current);
    assert_eq!(resealed(|b| b[40..48].fill(0)), current);
    // previous partly zero: each field zeroed alone, and each field alone left
    assert_eq!(resealed(|b| b[80..88].fill(0)), previous);
    assert_eq!(resealed(|b| b[88..104].fill(0)), previous);
    assert_eq!(resealed(|b| b[104..112].fill(0)), previous);
    assert_eq!(resealed(|b| b[80..112].fill(0)), previous, "a root digest alone is a partial tuple");
    assert_eq!(resealed(|b| b[88..144].fill(0)), previous, "a generation alone is a partial tuple");
    // previous not older than current, or naming the current index
    assert_eq!(resealed(|b| b[80..88].copy_from_slice(&7u64.to_le_bytes())), Err(WireError::Stale { current: 7, proposed: 7 }));
    assert_eq!(resealed(|b| b[80..88].copy_from_slice(&9u64.to_le_bytes())), Err(WireError::Stale { current: 9, proposed: 7 }));
    assert_eq!(resealed(|b| b[88..104].fill(0x11)), Err(WireError::Invalid { field: "previous index" }));
    // an absent previous tuple is fine
    assert!(resealed(|b| b[80..144].fill(0)).unwrap().previous.is_none());
}

#[test]
fn selector_random_bytes_never_panic() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let good = golden_selector().encode().unwrap();
    for _ in 0..4096 {
        let mut b = good;
        for _ in 0..1 + rng.next() % 6 {
            let i = (rng.next() % 188) as usize;
            b[i] = rng.next() as u8;
        }
        reseal(&mut b);
        if let Ok(s) = SelectorV2::decode(&b) {
            assert_eq!(s.encode().unwrap(), b, "a decoded selector encodes to its bytes");
        }
    }
}

#[test]
fn selector_advance_refuses_rollback_and_stale_writers() {
    let g6 = SelectorV2::new(tuple(6, 0x22, 0x0fff, 0xcd), Some(tuple(5, 0x33, 1, 1))).unwrap();
    let g7 = g6.advance(tuple(7, 0x11, 0x1234, 0xab)).unwrap();
    assert_eq!(g7.previous, Some(g6.current));
    assert_eq!(SelectorV2::validate_advance(Some(&g6), &g7), Ok(()));
    // a current-only successor drops the fallback but still advances
    assert_eq!(SelectorV2::validate_advance(Some(&g6), &SelectorV2::new(g7.current, None).unwrap()), Ok(()));
    // a cold store takes only a current-only selector
    assert_eq!(SelectorV2::validate_advance(None, &SelectorV2::new(g7.current, None).unwrap()), Ok(()));
    assert_eq!(SelectorV2::validate_advance(None, &g7), Err(WireError::Invalid { field: "previous generation" }));
    // rollback, republish and same-generation writers
    assert_eq!(SelectorV2::validate_advance(Some(&g7), &g6), Err(WireError::Stale { current: 7, proposed: 6 }));
    assert_eq!(SelectorV2::validate_advance(Some(&g7), &g7), Err(WireError::Stale { current: 7, proposed: 7 }));
    // a writer that read g6 and advanced it after g7 was published
    let late = g6.advance(tuple(8, 0x44, 9, 9)).unwrap();
    assert_eq!(SelectorV2::validate_advance(Some(&g7), &late), Err(WireError::Invalid { field: "previous generation" }));
    // a new generation names a fresh index: neither the current nor the advertised previous one
    assert_eq!(g7.advance(tuple(8, 0x11, 0x1234, 0xab)), Err(WireError::Invalid { field: "previous index" }));
    let reuse_current = SelectorV2::new(tuple(8, 0x11, 0x1234, 0xab), None).unwrap();
    assert_eq!(SelectorV2::validate_advance(Some(&g7), &reuse_current), Err(WireError::Invalid { field: "current index" }));
    let reuse_previous = SelectorV2::new(tuple(8, 0x22, 0x0fff, 0xcd), None).unwrap();
    assert_eq!(SelectorV2::validate_advance(Some(&g7), &reuse_previous), Err(WireError::Invalid { field: "current index" }));
    // an invalid candidate is refused before any comparison
    let bad = SelectorV2 { current: tuple(9, 0x55, 0, 1), previous: None };
    assert_eq!(SelectorV2::validate_advance(Some(&g7), &bad), Err(WireError::Invalid { field: "current generation" }));
    assert!(bad.encode().is_err());
}

// ------------------------------------------------------------ files and sections

const HEADER_GOLDEN: [u8; 40] = [
    b'M', b'K', b'P', b'P', b'C', b'K', b'0', b'1', 1, 0, 2, 0, 0, 0, 0, 0, //
    0, 2, 0, 0, 0, 0, 0, 0, 0x28, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
];

fn golden_header() -> FileHeader {
    FileHeader { magic: MAGIC_PACK, schema: 1, kind: 2, flags: 0, file_len: 0x200, dir_off: 0x28, dir_count: 2 }
}

fn row(section: u16, offset: u64, len: u64) -> SectionDirRow {
    SectionDirRow { section, encoding: SectionEncoding::Raw as u16, flags: 0, offset, stored_len: len, raw_len: len, count: 1, sha256: Digest32([section as u8; 32]) }
}

fn dir_bytes(rows: &[SectionDirRow]) -> Vec<u8> {
    let mut v = Vec::new();
    for r in rows {
        r.encode(&mut v).unwrap();
    }
    v
}

fn check_dir(header: &FileHeader, rows: &[SectionDirRow]) -> Result<u64, WireError> {
    let mut seen = 0;
    read_dir(header, &dir_bytes(rows), 0, |i, _| {
        assert_eq!(i, seen);
        seen += 1;
        Ok(())
    })?;
    Ok(seen)
}

#[test]
fn header_and_row_golden_bytes() {
    let mut v = Vec::new();
    golden_header().encode(&mut v).unwrap();
    assert_eq!(v.as_slice(), HEADER_GOLDEN.as_slice());
    assert_eq!(FileHeader::parse(&HEADER_GOLDEN, MAGIC_PACK, 1, 0, 0x200), Ok(golden_header()));

    let r = SectionDirRow { section: 5, encoding: 1, flags: 0, offset: 0x100, stored_len: 0x40, raw_len: 0x80, count: 9, sha256: Digest32([0x5a; 32]) };
    let mut expect = Vec::new();
    expect.extend_from_slice(&[5, 0, 1, 0, 0, 0, 0, 0]);
    expect.extend_from_slice(&0x100u64.to_le_bytes());
    expect.extend_from_slice(&0x40u64.to_le_bytes());
    expect.extend_from_slice(&0x80u64.to_le_bytes());
    expect.extend_from_slice(&9u64.to_le_bytes());
    expect.extend_from_slice(&[0x5a; 32]);
    let mut v = Vec::new();
    r.encode(&mut v).unwrap();
    assert_eq!(v, expect);
    assert_eq!(v.len(), SectionDirRow::LEN);
    let mut rd = WireReader::new(&v);
    assert_eq!(SectionDirRow::decode(&mut rd), Ok(r));
    assert_eq!(rd.finish(), Ok(()));
}

#[test]
fn header_fields_are_checked() {
    let h = golden_header();
    assert_eq!(h.validate(MAGIC_INDEX, 1, 0, 0x200), Err(WireError::BadMagic { found: MAGIC_PACK }));
    assert_eq!(h.validate(MAGIC_PACK, 2, 0, 0x200), Err(WireError::BadVersion { found: 1 }));
    assert_eq!(FileHeader { flags: 4, ..h }.validate(MAGIC_PACK, 1, 3, 0x200), Err(WireError::Reserved { field: "file flags" }));
    assert_eq!(FileHeader { flags: 2, ..h }.validate(MAGIC_PACK, 1, 3, 0x200), Ok(()));
    assert_eq!(h.validate(MAGIC_PACK, 1, 0, 0x201), Err(WireError::Invalid { field: "file length" }));
    assert_eq!(FileHeader { dir_off: 39, ..h }.validate(MAGIC_PACK, 1, 0, 0x200), Err(WireError::OutOfBounds { field: "directory" }));
    assert_eq!(FileHeader { dir_count: u64::MAX / 72 + 1, ..h }.validate(MAGIC_PACK, 1, 0, 0x200), Err(WireError::Overflow { field: "directory" }));
    assert_eq!(FileHeader { dir_off: u64::MAX - 10, ..h }.validate(MAGIC_PACK, 1, 0, 0x200), Err(WireError::Overflow { field: "directory" }));
    assert_eq!(FileHeader { dir_count: 7, ..h }.validate(MAGIC_PACK, 1, 0, 0x200), Err(WireError::OutOfBounds { field: "directory" }));
    assert!(FileHeader::parse(&HEADER_GOLDEN[..39], MAGIC_PACK, 1, 0, 0x200).is_err());
}

#[test]
fn directory_rows_are_checked() {
    // header 0..40, directory 40..184, sections from 184 to 512
    let h = golden_header();
    assert_eq!(check_dir(&h, &[row(1, 0xb8, 8), row(2, 0x100, 0x100)]), Ok(2));
    // a zero-length row is fine anywhere past the header
    assert_eq!(check_dir(&h, &[row(1, 0xb8, 0), row(2, 0xb8, 8)]), Ok(2));
    // ranges: past the end, wrapping, inside the header, across the directory
    assert_eq!(check_dir(&h, &[row(1, 0xb8, 8), row(2, 0x1f0, 0x11)]), Err(WireError::OutOfBounds { field: "section range" }));
    assert_eq!(check_dir(&h, &[row(1, 0xb8, 8), row(2, u64::MAX, 2)]), Err(WireError::Overflow { field: "section range" }));
    assert_eq!(check_dir(&h, &[row(1, 8, 8), row(2, 0x100, 8)]), Err(WireError::OutOfBounds { field: "section range" }));
    assert_eq!(check_dir(&h, &[row(1, 0x30, 8), row(2, 0x100, 8)]), Err(WireError::OutOfBounds { field: "section range" }));
    assert_eq!(check_dir(&h, &[row(1, 0xb0, 16), row(2, 0x100, 8)]), Err(WireError::OutOfBounds { field: "section range" }));
    // overlapping and descending rows
    assert_eq!(check_dir(&h, &[row(1, 0x100, 0x20), row(2, 0x11f, 8)]), Err(WireError::Overlap { first: 0, second: 1 }));
    assert_eq!(check_dir(&h, &[row(1, 0x100, 0x20), row(2, 0xc0, 8)]), Err(WireError::Overlap { first: 0, second: 1 }));
    // encodings and flags
    let mut lz = row(1, 0xb8, 8);
    lz.encoding = SectionEncoding::Lz4Block as u16;
    lz.raw_len = 64;
    assert_eq!(check_dir(&h, &[lz, row(2, 0x100, 8)]), Ok(2));
    assert_eq!(check_dir(&h, &[SectionDirRow { stored_len: 0, ..lz }, row(2, 0x100, 8)]), Err(WireError::Invalid { field: "lz4 section length" }));
    assert_eq!(check_dir(&h, &[SectionDirRow { raw_len: 9, ..row(1, 0xb8, 8) }, row(2, 0x100, 8)]), Err(WireError::Invalid { field: "raw section length" }));
    assert_eq!(check_dir(&h, &[SectionDirRow { encoding: 2, ..row(1, 0xb8, 8) }, row(2, 0x100, 8)]),
        Err(WireError::UnknownTag { field: "section encoding", tag: 2 }));
    assert_eq!(check_dir(&h, &[SectionDirRow { flags: 1, ..row(1, 0xb8, 8) }, row(2, 0x100, 8)]), Err(WireError::Reserved { field: "section flags" }));
    // directory bytes that are not exactly dir_count rows
    let mut long = dir_bytes(&[row(1, 0xb8, 8), row(2, 0x100, 8)]);
    long.push(0);
    assert_eq!(read_dir(&h, &long, 0, |_, _| Ok(())), Err(WireError::Invalid { field: "directory length" }));
    assert_eq!(read_dir(&h, &long[..100], 0, |_, _| Ok(())), Err(WireError::Invalid { field: "directory length" }));
    assert!(row(1, 0x100, 0x20).overlaps(&row(2, 0x11f, 1)).unwrap());
    assert!(!row(1, 0x100, 0x20).overlaps(&row(2, 0x120, 1)).unwrap());
    assert!(!row(1, 0x100, 0x20).overlaps(&row(2, 0x110, 0)).unwrap());
    assert!(row(1, u64::MAX, 2).overlaps(&row(2, 0, 1)).is_err());
}

#[test]
fn many_rows_validate_in_one_pass() {
    let n = 2000u64;
    let dir_off = FileHeader::LEN as u64;
    let first = dir_off + n * SectionDirRow::LEN as u64;
    let h = FileHeader { dir_count: n, file_len: first + n * 16, dir_off, ..golden_header() };
    let rows: Vec<_> = (0..n).map(|i| row(i as u16, first + i * 16, 16)).collect();
    assert_eq!(check_dir(&h, &rows), Ok(n));
}

#[test]
fn file_mutations_never_panic() {
    let h = golden_header();
    let mut file = Vec::new();
    h.encode(&mut file).unwrap();
    file.extend_from_slice(&dir_bytes(&[row(1, 0xb8, 8), row(2, 0x100, 0x100)]));
    file.resize(0x200, 0);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for _ in 0..4096 {
        let mut f = file.clone();
        for _ in 0..1 + rng.next() % 4 {
            let i = (rng.next() % 184) as usize;
            f[i] = rng.next() as u8;
        }
        let Ok(h) = FileHeader::parse(&f, MAGIC_PACK, 1, 0, f.len() as u64) else { continue };
        let (Ok(at), Ok(end)) = (to_usize(h.dir_off, "d"), h.dir_end().and_then(|e| to_usize(e, "d"))) else { continue };
        let _ = read_dir(&h, &f[at..end], 0, |_, r| r.validate(&h, 0));
    }
}

#[test]
fn frame_locator_round_trip_and_bounds() {
    let l = FrameLocator { pack_id: FileId16([3; 16]), frame_id: 1 << 40, raw_offset: 0x1_0000, raw_len: 0x2_0000 };
    let mut v = Vec::new();
    l.encode(&mut v).unwrap();
    assert_eq!(v.len(), FrameLocator::LEN);
    assert_eq!(FrameLocator::decode(&mut WireReader::new(&v)), Ok(l));
    assert_eq!(l.raw_end(0x3_0000), Ok(0x3_0000));
    assert_eq!(l.raw_end(0x2_ffff), Err(WireError::OutOfBounds { field: "locator span" }));
    assert_eq!(FrameLocator { raw_offset: u64::MAX, ..l }.raw_end(u64::MAX), Err(WireError::Overflow { field: "locator span" }));
    assert_eq!(FrameLocator { pack_id: FileId16::ZERO, ..l }.raw_end(u64::MAX), Err(WireError::Invalid { field: "locator pack" }));
    assert!(FrameLocator::decode(&mut WireReader::new(&v[..39])).is_err());
}

// ------------------------------------------------------------ relocations

#[test]
fn reloc_golden_bytes_with_a_wide_negative_addend() {
    let r = WireReloc { off: 0x1020_3040, field: RelocField::A64Branch26, role: RelocRole::Call, local: 7, addend: -0x1_0000_0001 };
    let mut v = Vec::new();
    r.encode(&mut v).unwrap();
    assert_eq!(v.as_slice(), &[0x40, 0x30, 0x20, 0x10, 9, 3, 7, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xfe, 0xff, 0xff, 0xff]);
    assert_eq!(WireReloc::decode(&mut WireReader::new(&v)), Ok(r));
    let max = WireReloc { off: u32::MAX, field: RelocField::Note, role: RelocRole::Resume, local: WireReloc::NO_LOCAL, addend: i64::MIN };
    let mut v = Vec::new();
    max.encode(&mut v).unwrap();
    assert_eq!(WireReloc::decode(&mut WireReader::new(&v)), Ok(max));
}

#[test]
fn reloc_tags_and_sites_are_checked() {
    let mut v = Vec::new();
    WireReloc { off: 0, field: RelocField::Pool64, role: RelocRole::Sym, local: 0, addend: 0 }.encode(&mut v).unwrap();
    let mut bad = v.clone();
    bad[4] = 11;
    assert_eq!(WireReloc::decode(&mut WireReader::new(&bad)), Err(WireError::UnknownTag { field: "reloc field", tag: 11 }));
    let mut bad = v.clone();
    bad[5] = 8;
    assert_eq!(WireReloc::decode(&mut WireReader::new(&bad)), Err(WireError::UnknownTag { field: "reloc role", tag: 8 }));
    assert_eq!(WireReloc::decode(&mut WireReader::new(&v[..17])), Err(WireError::Truncated { at: 10, need: 8 }));

    let widths = [8, 4, 4, 4, 4, 4, 4, 4, 8, 4, 0];
    for (tag, width) in widths.into_iter().enumerate() {
        let field = RelocField::from_u8(tag as u8).unwrap();
        assert_eq!(field as u8, tag as u8);
        assert_eq!(field.width(), width);
        let r = WireReloc { off: 16, field, role: RelocRole::Sym, local: WireReloc::NO_LOCAL, addend: 0 };
        assert_eq!(r.check(16 + width, 0), Ok(()));
        if width > 0 {
            assert_eq!(r.check(15 + width, 0), Err(WireError::OutOfBounds { field: "reloc site" }));
        }
    }
    for tag in 0..8 {
        assert_eq!(RelocRole::from_u8(tag).unwrap() as u8, tag);
    }
    let r = WireReloc { off: u32::MAX, field: RelocField::Pool64, role: RelocRole::Slot, local: 2, addend: 0 };
    assert_eq!(r.check(u32::MAX as u64 + 8, 3), Ok(()));
    assert_eq!(r.check(u32::MAX as u64 + 8, 2), Err(WireError::OutOfBounds { field: "reloc symbol" }));
}

#[test]
fn relocs_beyond_u16_counts_round_trip() {
    let n = 70_000u32;
    let mut v = Vec::new();
    for i in 0..n {
        WireReloc { off: i * 4, field: RelocField::from_u8((i % 11) as u8).unwrap(), role: RelocRole::from_u8((i % 8) as u8).unwrap(), local: i,
            addend: (i as i64 - 35_000) << 33 }.encode(&mut v).unwrap();
    }
    assert_eq!(v.len(), n as usize * WireReloc::LEN);
    let mut r = WireReader::new(&v);
    for i in 0..n {
        let x = WireReloc::decode(&mut r).unwrap();
        assert_eq!((x.off, x.local, x.addend), (i * 4, i, (i as i64 - 35_000) << 33));
        assert_eq!(x.check(n as u64 * 4 + 8, n as u64), Ok(()));
    }
    assert_eq!(r.finish(), Ok(()));
}

// ------------------------------------------------------------ tiers and features

fn verdict(rank: TierRank, verified: bool, provisional: bool) -> TierVerdict {
    let pgo = rank == TierRank::O3Pgo;
    TierVerdict { rank, mode: LoweringMode::Normal, verified, provisional, counting_eligible: false, capped: false, profile_present: pgo, profile_gen: pgo as u64 }
}

#[test]
fn tier_verdict_golden_bytes_and_flags() {
    let v = TierVerdict { profile_gen: 0x0102, counting_eligible: true, ..verdict(TierRank::O3Pgo, true, false) };
    let mut b = Vec::new();
    v.encode(&mut b).unwrap();
    assert_eq!(b.as_slice(), &[4, 0, 0b10101, 2, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(TierVerdict::decode(&mut WireReader::new(&b)), Ok(v));
    let mut bad = b.clone();
    bad[2] |= 0x20;
    assert_eq!(TierVerdict::decode(&mut WireReader::new(&bad)), Err(WireError::Reserved { field: "tier flags" }));
    let mut bad = b.clone();
    bad[0] = 6;
    assert_eq!(TierVerdict::decode(&mut WireReader::new(&bad)), Err(WireError::UnknownTag { field: "tier", tag: 6 }));
    let mut bad = b.clone();
    bad[1] = 4;
    assert_eq!(TierVerdict::decode(&mut WireReader::new(&bad)), Err(WireError::UnknownTag { field: "lowering mode", tag: 4 }));
    // stored bytes are for ever: O3Full took the one after O3Pgo's, though it ranks below it
    assert_eq!(TierRank::ALL.map(TierRank::to_u8), [0, 1, 2, 3, 5, 4]);
    assert!(TierRank::ALL.iter().all(|&r| TierRank::from_u8(r.to_u8()) == Ok(r)));
    assert!(TierRank::ALL.is_sorted());
}

#[test]
fn tier_verdict_combinations_are_checked() {
    let profile = Err(WireError::Invalid { field: "tier profile" });
    // measured PGO only with a profile, and a profile only on measured PGO
    assert_eq!(TierVerdict { profile_present: false, profile_gen: 0, ..verdict(TierRank::O3Pgo, true, false) }.validate(), profile);
    assert_eq!(TierVerdict { profile_present: true, profile_gen: 1, ..verdict(TierRank::O3Baseline, true, false) }.validate(), profile);
    assert_eq!(TierVerdict { profile_gen: 0, ..verdict(TierRank::O3Pgo, true, false) }.validate(), profile);
    assert_eq!(TierVerdict { profile_gen: 3, ..verdict(TierRank::O2, true, false) }.validate(), profile);
    // compile-time evaluation code is baseline only
    assert_eq!(TierVerdict { mode: LoweringMode::Ctfe, ..verdict(TierRank::InternalBase, true, false) }.validate(), Ok(()));
    assert_eq!(TierVerdict { mode: LoweringMode::Ctfe, ..verdict(TierRank::O2, true, false) }.validate(), Err(WireError::Invalid { field: "ctfe tier" }));
    let mut b = Vec::new();
    assert!(TierVerdict { profile_gen: 3, ..verdict(TierRank::O2, true, false) }.encode(&mut b).is_err());
    // decode refuses the same combinations
    let mut b = Vec::new();
    verdict(TierRank::O3Pgo, true, false).encode(&mut b).unwrap();
    b[0] = TierRank::O3Baseline.to_u8();
    assert_eq!(TierVerdict::decode(&mut WireReader::new(&b)), Err(WireError::Invalid { field: "tier profile" }));
}

#[test]
fn tier_preference_matrix() {
    use TierRank::*;
    let mut all = Vec::new();
    for rank in TierRank::ALL {
        for verified in [false, true] {
            for provisional in [false, true] {
                all.push(verdict(rank, verified, provisional));
            }
        }
    }
    all.push(TierVerdict { profile_gen: 9, ..verdict(O3Pgo, true, false) });
    // an invalid verdict (a profile below O3) is never eligible
    all.push(TierVerdict { profile_present: true, profile_gen: 1, ..verdict(O2, true, false) });

    for a in &all {
        assert_eq!(a.preference(a), Some(Ordering::Equal));
        assert!(!a.better_than(a), "a tie keeps the incumbent");
        for b in &all {
            assert_eq!(a.preference(b), b.preference(a).map(Ordering::reverse), "antisymmetric: {a:?} {b:?}");
            if a.better_than(b) && !a.eligible() {
                assert!(!b.eligible(), "an ineligible candidate displaced an eligible one: {a:?} over {b:?}");
            }
            if b.eligible() && !a.eligible() {
                assert!(!a.better_than(b), "{a:?} displaced {b:?}");
            }
            for c in &all {
                if a.better_than(b) && b.better_than(c) {
                    assert!(a.better_than(c), "transitive: {a:?} {b:?} {c:?}");
                }
            }
        }
    }
    // eligibility before tier: a verified O1 holds against unverified O3
    assert!(verdict(O1, true, false).better_than(&verdict(O3Pgo, false, false)));
    assert!(!verdict(O3Pgo, false, false).better_than(&verdict(O1, true, false)));
    // tier, then completeness: provisional O2 over complete O1, complete O2 over provisional O2
    assert!(verdict(O3Baseline, true, false).better_than(&verdict(O2, true, false)));
    assert!(verdict(O3Full, true, false).better_than(&verdict(O3Baseline, true, false)));
    assert!(verdict(O3Pgo, true, false).better_than(&verdict(O3Full, true, false)));
    assert!(verdict(O2, true, true).better_than(&verdict(O1, true, false)));
    assert!(verdict(O2, true, false).better_than(&verdict(O2, true, true)));
    assert!(verdict(InternalBase, true, false).better_than(&verdict(InternalBase, true, true)));
    // a newer profile of the lineage wins; the counting and cap bits do not rank
    let pgo = |profile_gen| TierVerdict { profile_gen, ..verdict(O3Pgo, true, false) };
    assert!(pgo(5).better_than(&pgo(4)));
    assert!(!pgo(4).better_than(&pgo(5)));
    assert_eq!(TierVerdict { capped: true, counting_eligible: true, ..pgo(4) }.preference(&pgo(4)), Some(Ordering::Equal));
    // modes never substitute for each other
    let plain = TierVerdict { mode: LoweringMode::Plain, ..verdict(O3Pgo, true, false) };
    assert_eq!(plain.preference(&verdict(O1, true, false)), None);
    assert!(!plain.better_than(&verdict(O1, true, false)));
    assert!(!verdict(O1, true, false).better_than(&plain));
}

#[test]
fn feature_negotiation_refuses_unknown_required_bits() {
    let supported = PoolFeatureFlags(0b0110);
    assert_eq!(PoolFeatureFlags::negotiate(PoolFeatureFlags(0b0010), PoolFeatureFlags(0b1100), supported), Ok(PoolFeatureFlags(0b0110)));
    assert_eq!(PoolFeatureFlags::negotiate(PoolFeatureFlags(0b1010), PoolFeatureFlags::NONE, supported), Err(WireError::UnknownFeatures { bits: 0b1000 }));
    assert_eq!(PoolFeatureFlags::negotiate(PoolFeatureFlags(0b0010), PoolFeatureFlags(0b0010), supported), Err(WireError::Invalid { field: "features" }));
    assert_eq!(PoolFeatureFlags::negotiate(PoolFeatureFlags(1 << 63), PoolFeatureFlags::NONE, PoolFeatureFlags::SUPPORTED),
        Err(WireError::UnknownFeatures { bits: 1 << 63 }));
    assert_eq!(PoolFeatureFlags::negotiate(PoolFeatureFlags::NONE, PoolFeatureFlags(u64::MAX), PoolFeatureFlags::SUPPORTED), Ok(PoolFeatureFlags::SUPPORTED));
    assert!(PoolFeatureFlags(0b0110).contains(PoolFeatureFlags(0b0100)));
    assert!(!PoolFeatureFlags(0b0110).contains(PoolFeatureFlags(0b1100)));
}

// ------------------------------------------------------------ launch vocabulary

fn hit() -> LaunchVerdict {
    LaunchVerdict { version: LaunchVerdict::VERSION, miss: None, generation: 3, required: 12_000, linked: 12_000, missing: 0, compiled: 0,
        demand: 0, urgent: 0, front: FrontStatus::NotNeeded, first_present_us: Some(0), elapsed_us: 0 }
}

#[test]
fn launch_verdict_log_line_round_trips() {
    use alloc::string::ToString;
    let line = hit().to_string();
    assert_eq!(line, "relax-pool-launch v1 hit gen=3 required=12000 linked=12000 missing=0 compiled=0 demand=0 urgent=0 front=not-needed first_present_us=0 elapsed_us=0");
    assert_eq!(LaunchVerdict::parse(&line), Ok(hit()));
    let miss = LaunchVerdict { miss: Some(MissReason::SealMismatch), generation: 0, linked: 0, missing: 12_000, front: FrontStatus::Failed, first_present_us: None,
        elapsed_us: 41, ..hit() };
    let line = miss.to_string();
    assert!(line.contains(" miss=seal-mismatch ") && line.contains(" first_present_us=- "));
    assert_eq!(LaunchVerdict::parse(&["[jit] 12.5 s ", line.as_str()].concat()), Ok(miss));
    for r in MissReason::ALL {
        assert_eq!(MissReason::parse(r.as_str()), Some(r));
    }
    for f in [FrontStatus::NotNeeded, FrontStatus::Pending, FrontStatus::Ready, FrontStatus::Failed] {
        assert_eq!(FrontStatus::parse(f.as_str()), Some(f));
    }
}

#[test]
fn launch_verdict_parse_is_strict() {
    use alloc::string::ToString;
    let line = hit().to_string();
    assert_eq!(LaunchVerdict::parse("no verdict here"), Err(WireError::Invalid { field: "launch tag" }));
    assert_eq!(LaunchVerdict::parse(&line.replace(" v1 ", " v2 ")), Err(WireError::BadVersion { found: 2 }));
    assert_eq!(LaunchVerdict::parse(&line.replace(" hit ", " miss=bogus ")), Err(WireError::Invalid { field: "launch outcome" }));
    assert_eq!(LaunchVerdict::parse(&line.replace("linked=", "linkd=")), Err(WireError::Invalid { field: "linked" }));
    assert_eq!(LaunchVerdict::parse(&line.replace("missing=0 compiled=0", "compiled=0 missing=0")), Err(WireError::Invalid { field: "missing" }));
    assert_eq!(LaunchVerdict::parse(&line.replace("gen=3", "gen=-3")), Err(WireError::Invalid { field: "gen" }));
    assert_eq!(LaunchVerdict::parse(&line.replace("front=not-needed", "front=done")), Err(WireError::Invalid { field: "front" }));
    assert_eq!(LaunchVerdict::parse(&[line.as_str(), " extra=1"].concat()), Err(WireError::Invalid { field: "launch trailing field" }));
    assert_eq!(LaunchVerdict::parse(&line[..line.len() - 13]), Err(WireError::Invalid { field: "elapsed_us" }));
}

#[test]
fn strict_warm_needs_a_clean_hit() {
    assert!(hit().strict_warm(), "a zero-duration hit is a valid strict warm launch");
    assert!(LaunchVerdict { front: FrontStatus::Ready, elapsed_us: 50_000, ..hit() }.strict_warm());
    for v in [
        LaunchVerdict { miss: Some(MissReason::ColdStore), ..hit() },
        LaunchVerdict { generation: 0, ..hit() },
        LaunchVerdict { missing: 1, linked: 11_999, ..hit() },
        LaunchVerdict { linked: 11_999, ..hit() },
        LaunchVerdict { compiled: 1, ..hit() },
        LaunchVerdict { demand: 1, ..hit() },
        LaunchVerdict { urgent: 1, ..hit() },
        LaunchVerdict { front: FrontStatus::Failed, ..hit() },
    ] {
        assert!(!v.strict_warm(), "{v:?}");
    }
}

// ------------------------------------------------------------ storage contract

/// A one-key in-memory publisher: the reference behaviour every backend's compare-and-publish
/// keeps (compare against the expected bytes and the source fence, refuse a non-advance).
struct MemPublisher {
    selected: core::cell::Cell<Option<SelectorV2>>,
    sequence: u64,
}

impl PoolPublisher for MemPublisher {
    fn compare_publish(&self, expected: Option<&SelectorV2>, source: &SourceFence, candidate: &SelectorV2) -> Result<PublishOutcome, PoolError> {
        let observed = self.selected.get();
        if observed.as_ref() == Some(candidate) {
            return Ok(PublishOutcome::Unchanged { observed });
        }
        if observed.as_ref() != expected || source.sequence != self.sequence {
            return Ok(PublishOutcome::Unchanged { observed });
        }
        SelectorV2::validate_advance(observed.as_ref(), candidate)?;
        self.selected.set(Some(*candidate));
        Ok(PublishOutcome::Committed { generation: candidate.current.generation })
    }
}

#[test]
fn compare_publish_reference_behaviour() {
    let store = MemPublisher { selected: core::cell::Cell::new(None), sequence: 4 };
    let fence = SourceFence { sequence: 4, seal: Digest32([1; 32]) };
    let g1 = SelectorV2::new(tuple(1, 0x10, 64, 1), None).unwrap();
    let g2 = g1.advance(tuple(2, 0x20, 64, 2)).unwrap();
    assert_eq!(store.compare_publish(None, &fence, &g1), Ok(PublishOutcome::Committed { generation: 1 }));
    // a second writer that also read "no selector" loses and sees the winner
    assert_eq!(store.compare_publish(None, &fence, &SelectorV2::new(tuple(1, 0x30, 64, 3), None).unwrap()), Ok(PublishOutcome::Unchanged { observed: Some(g1) }));
    // a moved source refuses the publish
    assert_eq!(store.compare_publish(Some(&g1), &SourceFence { sequence: 5, ..fence }, &g2), Ok(PublishOutcome::Unchanged { observed: Some(g1) }));
    assert_eq!(store.compare_publish(Some(&g1), &fence, &g2), Ok(PublishOutcome::Committed { generation: 2 }));
    // republishing the selected root is unchanged; a rollback against the right expectation is refused
    assert_eq!(store.compare_publish(Some(&g1), &fence, &g2), Ok(PublishOutcome::Unchanged { observed: Some(g2) }));
    assert_eq!(store.compare_publish(Some(&g2), &fence, &g1), Err(PoolError::Wire(WireError::Stale { current: 2, proposed: 1 })));
    assert_eq!(store.selected.get(), Some(g2));
    assert_eq!(PoolFileKind::Pack.magic(), *b"MKPPCK01");
    assert_eq!(PoolFileKind::Index.magic(), *b"MKPIDX01");
    let cancel = core::sync::atomic::AtomicBool::new(false);
    assert!(!cancel.cancelled() && !NeverCancel.cancelled());
    cancel.store(true, core::sync::atomic::Ordering::Release);
    assert!(cancel.cancelled());
}

mod body_contract {
    use crate::record::tests::{a64_record, d, ro_record, A64_CODE, DIAG};
    use crate::record::*;
    use crate::frame::PackLayout;
    use crate::lines::FunctionLines;
    use crate::v3::{LineRow, Lines, Site};
    use crate::{Digest32, FileId16, FrameLocator, NeverCancel, TierRank, TierVerdict, WireError, WireReader};
    use alloc::{string::String, vec::Vec};

    fn sha(bytes: &[u8]) -> Digest32 {
        crate::index::sha256(bytes, &NeverCancel).unwrap()
    }

    fn stamp() -> BodyFeatureStamp {
        BodyFeatureStamp { ir_feature_mask: 0x101, feature_epoch: d(5), core_abi: 7 }
    }

    #[test]
    fn one_stored_record_serves_each_identity_that_authenticates_it() {
        let record = |body: FnRecord<'static>| {
            let mut r = StampedFnRecord { body, stamp: stamp() };
            r.body.object_id = r.digest(&sha).unwrap();
            r
        };
        let own = record(a64_record());
        let twin = record(FnRecord { fn_code_key: d(0xf7), cert_digest: d(0xc7), ..a64_record() });
        assert_ne!(own.body.object_id, twin.body.object_id);
        assert_eq!(own.body_digest(&sha), twin.body_digest(&sha));
        let mut bytes = Vec::new();
        own.encode(&mut bytes).unwrap();
        let read = |bytes: &'static [u8], as_: &StampedFnRecord<'_>| StampedFnRecord::decode_as(bytes, as_.body.object_id, as_.body.fn_code_key,
            as_.body.cert_digest, |parts| sha(&parts.concat()));
        assert_eq!(StampedFnRecord::stored_body_digest(&bytes, |parts| sha(&parts.concat())), own.body_digest(&sha));
        assert!(StampedFnRecord::stored_body_digest(&bytes[..64], |parts| sha(&parts.concat())).is_err());
        let bytes: &'static [u8] = bytes.leak();
        assert_eq!(read(bytes, &own), Ok(own));
        assert_eq!(read(bytes, &twin), Ok(twin), "the reader's own identity, never the stored one");
        // An identity that did not elect this body is refused, as are changed bytes.
        assert!(read(bytes, &StampedFnRecord { body: FnRecord { cert_digest: d(0xc8), ..twin.body }, ..twin }).is_err());
        assert!(read(bytes, &StampedFnRecord { body: FnRecord { object_id: own.body.object_id, ..twin.body }, ..twin }).is_err());
        let code = bytes.windows(A64_CODE.len()).position(|w| w == A64_CODE).unwrap();
        for at in [RecordHeader::LEN, RecordHeader::LEN + BodyFeatureStamp::LEN + 96, code, bytes.len() - 1] {
            let mut bad = bytes.to_vec();
            bad[at] ^= 2;
            assert!(read(bad.leak(), &twin).is_err(), "byte {at}");
        }
        // Anything but the identity keeps records apart, a tier or a diagnostic included.
        for other in [FnRecord { verdict: TierVerdict { rank: TierRank::O1, ..a64_record().verdict }, ..a64_record() },
            FnRecord { diag: DiagTail::new(&DIAG[..2]), ..a64_record() }, FnRecord { frame_size: 64, ..a64_record() }] {
            assert_ne!(record(other).body_digest(&sha), own.body_digest(&sha));
        }
    }

    #[test]
    fn feature_stamp_is_authenticated_and_checked_for_the_receiver() {
        let mut rec = StampedFnRecord { body: a64_record(), stamp: stamp() };
        let id = rec.digest(&sha).unwrap();
        rec.body.object_id = id;
        let mut bytes = Vec::new();
        rec.encode(&mut bytes).unwrap();
        assert_eq!(rec.encoded_len(), Ok(bytes.len() as u64));
        assert_eq!(StampedFnRecord::decode_verified(&bytes, id, &sha), Ok(rec));
        assert!(StampedFnRecord::decode_verified(&bytes, d(9), &sha).is_err());
        let mut again = Vec::new();
        StampedFnRecord::decode(&bytes).unwrap().encode(&mut again).unwrap();
        assert_eq!(again, bytes);
        assert_eq!(FnRecord::decode_hot(&bytes), Err(WireError::BadVersion { found: 2 }));
        let mut original = Vec::new();
        rec.body.encode(&mut original).unwrap();
        assert_eq!(StampedFnRecord::decode_hot(&original), Err(WireError::BadVersion { found: 1 }));
        for n in 0..bytes.len() {
            assert!(StampedFnRecord::decode_hot(&bytes[..n]).is_err());
        }
        let start = RecordHeader::LEN;
        let mut stamp_reader = WireReader::new(&bytes[start..start + BodyFeatureStamp::LEN]);
        assert_eq!(BodyFeatureStamp::decode(&mut stamp_reader), Ok(stamp()));
        stamp_reader.finish().unwrap();
        for at in start..start + BodyFeatureStamp::LEN {
            let mut bad = bytes.clone();
            bad[at] ^= 2;
            assert!(StampedFnRecord::decode_verified(&bad, id, &sha).is_err());
        }
        for bad in [BodyFeatureStamp { ir_feature_mask: 0x100, ..stamp() }, BodyFeatureStamp { core_abi: 0, ..stamp() },
            BodyFeatureStamp { feature_epoch: Digest32::ZERO, ..stamp() }] {
            assert!(bad.encode(&mut Vec::new()).is_err());
        }
        let epoch = |arch, mask| (arch == TargetArch::Aarch64 && mask == 0x101).then_some(d(5));
        assert!(rec.validate_for(TargetArch::Aarch64, ABI_A64_LSE, 7, epoch).is_ok());
        assert!(rec.validate_for(TargetArch::Aarch64, ABI_A64_LSE, 7, |_, _| None).is_err());
        assert!(rec.validate_for(TargetArch::Aarch64, ABI_A64_LSE, 7, |_, _| Some(d(6))).is_err());
        assert!(rec.validate_for(TargetArch::Aarch64, ABI_A64_LSE, 8, epoch).is_err());
        assert!(rec.validate_for(TargetArch::Aarch64, 0, 7, epoch).is_err());
        assert!(rec.validate_for(TargetArch::Aarch64, ABI_A64_LSE | ABI_X64_AVX, 7, epoch).is_err());
        assert!(rec.validate_for(TargetArch::X86_64, ABI_X64_AVX, 7, epoch).is_err());
    }

    /// `leaf` inlined twice into the record's function: once directly, once through `mid`.
    fn lines(shift: u32) -> FunctionLines {
        let site = |parent, function, line| Site { parent, function, file: 1, line: line + shift, column: 4 };
        let row = |pc, site, file, line| LineRow { pc, site, file, line: line + shift, column: 8 };
        FunctionLines { strings: ["src/leaf.rs", "src/lib.rs", "lib::leaf", "lib::mid"].map(Into::into).into(), lines: Lines {
            sites: alloc::vec![site(0, 2, 10), site(0, 3, 11), site(2, 2, 20)],
            rows: alloc::vec![row(0, 0, 1, 9), row(4, 1, 0, 3), row(8, 3, 0, 3), row(16, 0, 1, 12)] } }
    }

    fn with_lines(body: FnRecord<'_>, lines: &FunctionLines) -> StampedFnRecord<'static> {
        let mut own = Vec::new();
        FnRecord { diag: DiagTail::EMPTY, ..body }.encode(&mut own).unwrap();
        let bytes = lines.encode(body.target_arch, body.text_len).unwrap().leak();
        let body = FnRecord::decode(own.leak()).unwrap();
        let mut r = StampedFnRecord { body: FnRecord { diag: DiagTail::EMPTY.with_lines(bytes), ..body }, stamp: stamp() };
        r.body.object_id = r.digest(&sha).unwrap();
        r
    }

    #[test]
    fn a_line_table_travels_with_its_record_and_is_no_part_of_its_identity() {
        let proofs = ReloadKind::ALL.map(|kind| ReloadDep { kind, subject: d(4), proof: d(kind as u8) });
        let mut deps = Vec::new();
        ReloadDeps(Table::new(&proofs)).encode(&mut deps).unwrap();
        let entries = [DiagEntry { kind: DiagKind::FnName, bytes: b"lib::run::<u8>" }, DiagEntry { kind: DiagKind::ReloadDeps, bytes: &deps }];
        for entries in [&entries[..], &[]] {
            let table = lines(0).encode(TargetArch::Aarch64, 24).unwrap();
            let mut bare = StampedFnRecord { body: FnRecord { diag: DiagTail::new(entries), ..a64_record() }, stamp: stamp() };
            bare.body.object_id = bare.digest(&sha).unwrap();
            let rec = StampedFnRecord { body: FnRecord { diag: bare.body.diag.with_lines(&table), ..bare.body }, ..bare };
            assert_eq!((rec.digest(&sha), rec.body_digest(&sha)), (bare.digest(&sha), bare.body_digest(&sha)));
            assert_eq!(rec.without_lines(), bare);
            let mut bytes = Vec::new();
            rec.encode(&mut bytes).unwrap();
            assert_eq!(rec.encoded_len(), Ok(bytes.len() as u64));
            let back = StampedFnRecord::decode_verified(&bytes, bare.body.object_id, &sha).unwrap();
            assert_eq!((back, back.without_lines()), (rec, bare));
            assert_eq!(back.body.diag.lines(), table);
            assert_eq!(back.body.diag_entries().unwrap().count(), entries.len() + 1);
            assert_eq!(back.body.reload_deps().is_ok(), !entries.is_empty());
            let mut stored = Vec::new();
            back.without_lines().encode(&mut stored).unwrap();
            let mut plain = Vec::new();
            bare.encode(&mut plain).unwrap();
            assert_eq!(stored, plain);
            // The checksum covers the table, the identity everything else.
            for at in 0..bytes.len() {
                let mut bad = bytes.clone();
                bad[at] ^= 1;
                assert!(StampedFnRecord::decode(&bad).is_err() || StampedFnRecord::decode_verified(&bad, bare.body.object_id, &sha).is_err(), "byte {at}");
            }
        }
        let table = lines(0).encode(TargetArch::Aarch64, 24).unwrap();
        assert!(DataRecord { diag: DiagTail::EMPTY.with_lines(&table), ..ro_record() }.validate().is_err());
        assert!(FnRecord { diag: DiagTail::new(&[DiagEntry { kind: DiagKind::Lines, bytes: &table }]), ..a64_record() }.validate().is_err());
    }

    #[test]
    fn line_tables_have_one_encoding_and_refuse_what_is_not_one() {
        let table = lines(0);
        let bytes = table.encode(TargetArch::Aarch64, 24).unwrap();
        let back = FunctionLines::decode(&bytes, TargetArch::Aarch64, 24).unwrap();
        assert_eq!(back.encode(TargetArch::Aarch64, 24).unwrap(), bytes);
        let frames = |t: &FunctionLines, pc| t.resolve(pc).map(|f| (f.function.map(String::from), String::from(f.file), f.line)).collect::<Vec<_>>();
        for pc in 0..24 { assert_eq!(frames(&back, pc), frames(&table, pc)); }
        let leaf = |line| (Some("lib::leaf".into()), "src/leaf.rs".into(), line);
        let lib = |name: Option<&str>, line| (name.map(Into::into), "src/lib.rs".into(), line);
        assert_eq!(frames(&back, 4), [leaf(3), lib(None, 10)]);
        assert_eq!(frames(&back, 15), [leaf(3), lib(Some("lib::mid"), 20), lib(None, 11)]);
        assert_eq!(frames(&back, 16), [lib(None, 12)]);
        // Unused strings and rows without news leave no trace.
        let mut padded = table.clone();
        padded.strings.push("src/unused.rs".into());
        padded.lines.rows.push(LineRow { pc: 20, ..table.lines.rows[3] });
        assert_eq!(padded.encode(TargetArch::Aarch64, 24).unwrap(), bytes);
        assert_eq!(FunctionLines::default().encode(TargetArch::Aarch64, 24).unwrap(), []);
        assert!(FunctionLines::decode(&[], TargetArch::Aarch64, 24).unwrap().resolve(0).next().is_none());
        for n in 1..bytes.len() { assert!(FunctionLines::decode(&bytes[..n], TargetArch::Aarch64, 24).is_err()); }
        for (at, bad) in [(0, LineRow { pc: 2, ..table.lines.rows[0] }), (3, LineRow { pc: 24, ..table.lines.rows[3] }),
            (0, LineRow { line: 0, ..table.lines.rows[0] }), (0, LineRow { file: 4, ..table.lines.rows[0] }), (1, LineRow { site: 4, ..table.lines.rows[1] })] {
            let mut t = table.clone();
            t.lines.rows[at] = bad;
            assert!(t.encode(TargetArch::Aarch64, 24).is_err());
        }
        for name in ["", "a\0b"] {
            let mut t = table.clone();
            t.strings[2] = name.into();
            assert!(t.encode(TargetArch::Aarch64, 24).is_err());
        }
    }

    /// Records keep no line table in their frames; each function finds its own in LINES, one that
    /// shares another's code included.
    #[test]
    fn a_pack_keeps_the_line_tables_of_its_functions_and_of_those_that_share_them() {
        use crate::frame::{check_pack, EncodedFunction, PackBuilder, PackDirectory, PackSection};
        let own = with_lines(a64_record(), &lines(0));
        let other = with_lines(FnRecord { frame_size: 64, ..a64_record() }, &lines(100));
        let bare = with_lines(FnRecord { frame_size: 80, ..a64_record() }, &FunctionLines::default());
        // Three functions with the code of the first: other lines, the same lines, none.
        let twins = [lines(7), lines(0), FunctionLines::default()].map(|l| l.encode(TargetArch::Aarch64, 24).unwrap());
        let mut encoded = Vec::new();
        other.encode(&mut encoded).unwrap();
        let data = Record::Data(ro_record());
        for optimal in [false, true] {
            let mut b = PackBuilder::new(4096).unwrap();
            if optimal { b = b.optimal(); }
            b.push(&data).unwrap();
            let row = b.push_stamped(&own).unwrap();
            assert_eq!(row.len, own.without_lines().encoded_len().unwrap());
            for (i, lines) in twins.iter().enumerate() { b.share_lines(&own.body, d(0xa0 + i as u8), lines).unwrap(); }
            let encoded = EncodedFunction::decode(&encoded).unwrap();
            assert_eq!(b.push_encoded(&encoded).unwrap().len, encoded.stored_len().unwrap());
            b.push_stamped(&bare).unwrap();
            let file = b.finish(&sha).unwrap();
            let head = &file[..PackLayout::HEAD_LEN];
            let layout = PackLayout::parse(head, file.len() as u64).unwrap();
            let (from, to) = layout.tables_range();
            let dir = PackDirectory::open(&layout, file[from as usize..to as usize].to_vec(), &sha).unwrap();
            let f = dir.tables().frame(0).unwrap();
            let mut raw = alloc::vec![0; f.raw_len as usize];
            dir.tables().decode_frame(0, &file[f.stored_off as usize..f.stored_end().unwrap() as usize], &sha, &mut raw).unwrap();
            assert!(!raw.windows(7).any(|w| w == b"src/lib"), "no path in the frames");
            let section = &file[layout.row(PackSection::Lines).offset as usize..];
            let packed = layout.lines(section, &sha).unwrap();
            let read = |record, id| packed.function(record, &id, TargetArch::Aarch64, 24).unwrap().encode(TargetArch::Aarch64, 24).unwrap();
            assert_eq!(read(1, own.body.object_id), own.body.diag.lines());
            for (i, lines) in twins.iter().enumerate() { assert_eq!(read(1, d(0xa0 + i as u8)), *lines, "sharer {i}"); }
            assert_eq!(read(2, other.body.object_id), other.body.diag.lines());
            assert!(read(0, d(1)).is_empty() && read(3, bare.body.object_id).is_empty() && read(9, d(1)).is_empty());
            let mut at = 0;
            for (i, r) in dir.tables().records().enumerate() {
                let loc = FrameLocator { pack_id: FileId16([1; 16]), frame_id: 0, raw_offset: at, raw_len: r.len };
                assert_eq!(dir.ordinal(&loc), Ok(i as u64));
                at += r.len;
            }
            // Damage there is seen by who reads it, and by nobody else.
            let mut bad = file.clone();
            *bad.last_mut().unwrap() ^= 1;
            assert_eq!(PackLayout::parse(&bad[..PackLayout::HEAD_LEN], bad.len() as u64), Ok(layout));
            assert!(layout.lines(&bad[layout.row(PackSection::Lines).offset as usize..], &sha).is_err());
            assert!(PackDirectory::open(&layout, bad[from as usize..to as usize].to_vec(), &sha).is_ok());
        }
        // Plain records, whose digest leaves the table out too, check whole.
        let mut plain = own.body;
        plain.object_id = plain.digest(&sha).unwrap();
        assert_eq!(plain.object_id, plain.without_lines().digest(&sha).unwrap());
        let mut b = PackBuilder::new(97).unwrap();
        b.push(&Record::Fn(plain)).unwrap();
        b.push(&data).unwrap();
        let file = b.finish(&sha).unwrap();
        check_pack(&file, &sha).unwrap();
        for at in PackLayout::HEAD_LEN..file.len() {
            let mut bad = file.clone();
            bad[at] ^= 4;
            assert!(check_pack(&bad, &sha).is_err(), "byte {at}");
        }
    }

    #[test]
    fn absent_reload_proofs_are_distinct_from_an_explicit_empty_set() {
        assert!(FnRecord { diag: DiagTail::EMPTY, ..a64_record() }.reload_deps().is_err());
        let entry = [DiagEntry { kind: DiagKind::ReloadDeps, bytes: &[0; 4] }];
        assert!(FnRecord { diag: DiagTail::new(&entry), ..a64_record() }.reload_deps().unwrap().0.is_empty());
        let dep = ReloadDep { kind: ReloadKind::Layout, subject: d(2), proof: d(3) };
        let mut bytes = Vec::new();
        ReloadDeps(Table::new(&[dep])).encode(&mut bytes).unwrap();
        for n in 0..bytes.len() { assert!(ReloadDeps::decode(&bytes[..n]).is_err()); }
        bytes[4] = 255;
        assert!(matches!(ReloadDeps::decode(&bytes), Err(WireError::UnknownTag { .. })));
        assert!(ReloadDeps::decode(&u32::MAX.to_le_bytes()).is_err());
        for bad in [dep, ReloadDep { subject: Digest32::ZERO, ..dep }, ReloadDep { proof: Digest32::ZERO, ..dep },
            ReloadDep { kind: ReloadKind::Nocapture, ..dep }] {
            assert!(ReloadDeps(Table::new(&[dep, bad])).encode(&mut Vec::new()).is_err());
        }
    }
}

mod block_access {
    use super::*;
    use crate::frame::{lz4_encode, PackBuilder, PackDirectory, PackLayout};
    use crate::index::Section;
    use crate::page::{encode_blocks, page_head_len, read_blocks, BlockFile, BlockTable, PageBlock, StoredBlock};
    use crate::record::{tests::{a64_record, ro_record}, BodyFeatureStamp, Record, RecordKind, StampedFnRecord};

    fn sha(bytes: &[u8]) -> Digest32 { index::sha256(bytes, &NeverCancel).unwrap() }

    #[test]
    fn block_heads_authenticate_independent_ordered_row_runs() {
        let raw = [3u8; 512];
        let mut packed = Vec::new();
        lz4_encode(&raw, &[], &mut packed).unwrap();
        for (kind, table) in [(BlockFile::Catalog, BlockTable::Refs), (BlockFile::App, BlockTable::Index(Section::Symbols))] {
            let blocks = [
                StoredBlock { table, encoding: SectionEncoding::Raw, raw_len: 16, bytes: &[4; 16] },
                StoredBlock { table, encoding: SectionEncoding::Lz4Block, raw_len: 512, bytes: &packed },
            ];
            let encode = || {
                let mut out = Vec::new();
                encode_blocks(kind, 3, &blocks, &sha, &mut out).unwrap();
                out
            };
            let mut file = encode();
            assert_eq!(file, encode());
            let n = page_head_len(&file).unwrap();
            let hash = sha(&file[..n]);
            let len = file.len() as u64;
            let open = |head: &[u8], hash| {
                let mut rows = Vec::new();
                read_blocks(kind, 3, len, hash, head, &sha, |b| { rows.push(b); Ok(()) }).map(|()| rows)
            };
            let rows = open(&file[..n], hash).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].first, 16 / table.width() as u64);
            let load = |b: PageBlock, bytes: &[u8]| {
                let mut out = alloc::vec![0; b.raw_len() as usize];
                b.decode(&bytes[b.offset() as usize..][..b.stored_len() as usize], &sha, &mut out).map(|()| out)
            };
            assert_eq!(load(rows[1], &file).unwrap(), raw);
            file[n] ^= 1;
            assert!(load(rows[0], &file).is_err());
            assert_eq!(load(rows[1], &file).unwrap(), raw);
            assert!(open(&file[..n - 1], hash).is_err());
            let start = FileHeader::LEN + 24;
            for at in [start, start + 2, start + 8, start + 16, start + 24, start + 32, start + SectionDirRow::LEN + 8] {
                let mut head = file[..n].to_vec();
                head[at..at + 2].fill(255);
                assert!(open(&head, hash).is_err());
                assert!(open(&head, sha(&head)).is_err());
            }
            let bad = StoredBlock { raw_len: 3, bytes: &[0; 3], ..blocks[0] };
            assert!(encode_blocks(kind, 3, &[bad], &sha, &mut Vec::new()).is_err());
        }
    }

    #[test]
    fn owned_pack_directory_checks_locator_before_decoding_a_cold_record() {
        let mut f = StampedFnRecord { body: a64_record(), stamp: BodyFeatureStamp {
            ir_feature_mask: 1, feature_epoch: Digest32([5; 32]), core_abi: 7,
        } };
        f.body.object_id = f.digest(&sha).unwrap();
        let data = Record::Data(ro_record());
        let build = || {
            let mut builder = PackBuilder::new(4096).unwrap();
            builder.push(&data).unwrap();
            builder.cut(None).unwrap();
            let entry = builder.push_stamped(&f).unwrap();
            (builder.finish(&sha).unwrap(), entry)
        };
        let (file, entry) = build();
        assert_eq!(file, build().0);
        let layout = PackLayout::parse(&file[..PackLayout::HEAD_LEN], file.len() as u64).unwrap();
        let (a, b) = layout.tables_range();
        let bytes = &file[a as usize..b as usize];
        let dir = PackDirectory::open(&layout, bytes.to_vec(), &sha).unwrap();
        let loc = FrameLocator { pack_id: FileId16([1; 16]), frame_id: 1, raw_offset: 0, raw_len: entry.len };
        assert_eq!(dir.record_spans(entry.id, entry.kind, &loc).unwrap().collect::<Vec<_>>(), [loc]);
        for bad in [FrameLocator { raw_offset: 1, ..loc }, FrameLocator { frame_id: 0, ..loc },
            FrameLocator { frame_id: u64::MAX, ..loc }, FrameLocator { raw_len: u64::MAX, ..loc }] {
            assert!(dir.record_spans(entry.id, entry.kind, &bad).is_err());
        }
        assert!(dir.record_spans(entry.id, RecordKind::Data, &loc).is_err());
        let row = dir.tables().frame(1).unwrap();
        let stored = &file[row.stored_off as usize..row.stored_end().unwrap() as usize];
        let mut raw = alloc::vec![0; row.raw_len as usize];
        dir.tables().decode_frame(1, stored, &sha, &mut raw).unwrap();
        assert_eq!(StampedFnRecord::decode_verified(&raw, entry.id, &sha).unwrap(), f);
        let mut corrupt = bytes.to_vec();
        corrupt[0] ^= 1;
        assert!(PackDirectory::open(&layout, corrupt, &sha).is_err());
    }
}

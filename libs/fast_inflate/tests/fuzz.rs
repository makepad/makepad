//! Fuzz target for the DEFLATE, zlib and gzip streams a peer's files can carry (PNG, zip, cab).
//! Input: byte 0 picks the container (0 raw deflate, 1 zlib, 2 gzip), the rest is the stream.
//! Seeds are our own compressor's output, built here; nothing is read from disk.
//!
//! The reference is the in-repo zune-inflate (gzip through its deflate body). For each stream it decodes to `v` (or fails):
//! - Into an output of length 0, 1, `v.len() - 1`, `v.len()` and `v.len() + 17` (exact-size
//!   allocations, so the bounds check of the unsafe word copies and ASan see every overrun), our
//!   decoder is never `Ok` with bytes other than `v` (`written == v.len()` and `out[..written] == v`).
//!   With less than `v.len()` of room it is never `Ok`.
//! - The `_vec` variants and `decompress_to_vec(_zlib)` are `Ok(v)` or `Err`, never another `Ok`.
//! - `deflate_decompress_from` with a history prefix only has to return.
//! - Disagreement on success (one decoder `Ok`, the other `Err`) is counted and its first two
//!   inputs printed, not asserted: two decoders can differ in strictness.

use makepad_fast_inflate::{
    deflate_compress, deflate_decompress, deflate_decompress_from, deflate_decompress_vec, gzip_compress, gzip_decompress,
    gzip_decompress_vec, inflate, zlib_compress, zlib_decompress, zlib_decompress_vec, zlib_decompress_vec_with_hint,
    DecompressError,
};
use makepad_fuzz::{Rng, Target};
use makepad_zune_inflate::{DeflateDecoder, DeflateOptions};
use std::sync::atomic::{AtomicUsize, Ordering};

static REF_OK_OURS_ERR: AtomicUsize = AtomicUsize::new(0);
static REF_ERR_OURS_OK: AtomicUsize = AtomicUsize::new(0);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn note(counter: &AtomicUsize, what: &str, input: &[u8]) {
    // gzip has no strict reference (its trailer is ours alone): not counted
    if input.first().is_some_and(|mode| mode % 3 == 2) {
        return;
    }
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 2 {
        eprintln!("fuzz_inflate mismatch {what} #{n}: {}", hex(input));
    }
}

fn reference(mode: u8, stream: &[u8]) -> Option<Vec<u8>> {
    let options = DeflateOptions::default().set_limit(1 << 26);
    let mut decoder = DeflateDecoder::new_with_options(stream, options);
    match mode {
        0 => decoder.decode_deflate(),
        1 => decoder.decode_zlib(),
        // The workspace builds zune-inflate without its gzip feature: the deflate body of a header
        // with no flags, whose trailer (crc, length) the reference does not check.
        _ if stream.len() >= 18 && stream[..4] == [0x1f, 0x8b, 8, 0] => DeflateDecoder::new_with_options(&stream[10..], options).decode_deflate(),
        _ => return None,
    }
    .ok()
}

fn ours(mode: u8, stream: &[u8], out: &mut [u8]) -> Result<(usize, usize), DecompressError> {
    match mode {
        0 => deflate_decompress(stream, out),
        1 => zlib_decompress(stream, out),
        _ => gzip_decompress(stream, out),
    }
}

fn ours_vec(mode: u8, stream: &[u8]) -> Result<Vec<u8>, DecompressError> {
    match mode {
        0 => deflate_decompress_vec(stream),
        1 => zlib_decompress_vec(stream),
        _ => gzip_decompress_vec(stream),
    }
}

fn run(bytes: &[u8]) {
    let Some((&first, stream)) = bytes.split_first() else { return };
    let mode = first % 3;
    let want = reference(mode, stream);

    let lens: Vec<usize> = match &want {
        Some(v) => vec![0, 1, v.len().saturating_sub(1), v.len(), v.len() + 17],
        None => vec![0, 1, 64, stream.len() * 3, 4096],
    };
    for len in lens {
        let mut out = vec![0xa5u8; len];
        let result = ours(mode, stream, &mut out);
        match (&want, result) {
            (Some(v), Ok((consumed, written))) => {
                assert!(consumed <= stream.len(), "consumed {consumed} past the input {}", stream.len());
                assert!(written <= len, "written {written} past the output {len}");
                assert!(written == v.len() && out[..written] == v[..], "Ok with output other than the reference (room {len}, reference {} bytes)", v.len());
            }
            (Some(v), Err(_)) if len > v.len() => note(&REF_OK_OURS_ERR, "reference Ok, ours Err", bytes),
            (Some(_), Err(_)) => {}
            (None, Ok((_, written))) => {
                assert!(written <= len, "written {written} past the output {len}");
                note(&REF_ERR_OURS_OK, "reference Err, ours Ok", bytes);
            }
            (None, Err(_)) => {}
        }
    }

    match (&want, ours_vec(mode, stream)) {
        (Some(v), Ok(got)) => assert!(&got == v, "_vec Ok with output other than the reference"),
        (Some(_), Err(_)) => note(&REF_OK_OURS_ERR, "reference Ok, ours Err (vec)", bytes),
        (None, Ok(_)) => note(&REF_ERR_OURS_OK, "reference Err, ours Ok (vec)", bytes),
        (None, Err(_)) => {}
    }
    match mode {
        0 => {
            if let (Some(v), Ok(got)) = (&want, inflate::decompress_to_vec(stream)) {
                assert!(&got == v, "decompress_to_vec Ok with output other than the reference");
            }
        }
        1 => {
            if let (Some(v), Ok(got)) = (&want, inflate::decompress_to_vec_zlib(stream)) {
                assert!(&got == v, "decompress_to_vec_zlib Ok with output other than the reference");
            }
            let hint = stream.len() * 2;
            if let (Some(v), Ok(got)) = (&want, zlib_decompress_vec_with_hint(stream, hint)) {
                assert!(&got == v, "zlib_decompress_vec_with_hint Ok with output other than the reference");
            }
            let _ = zlib_decompress_vec_with_hint(stream, 0);
        }
        _ => {}
    }

    // A history prefix: the matcher may read it, and a distance past it must be an error.
    if mode == 0 {
        for start in [0usize, 1, 32, 300] {
            let room = want.as_ref().map_or(256, |v| v.len() + 8);
            let mut out = vec![0x5au8; start + room];
            let _ = deflate_decompress_from(stream, &mut out, start);
        }
        let mut out = [0u8; 4];
        assert!(deflate_decompress_from(stream, &mut out, 5).is_err(), "start past the output must be an error");
    }
}

fn data_kinds() -> Vec<Vec<u8>> {
    let mut rng = Rng::new(0x1f1a7e);
    let zeros = vec![0u8; 300];
    let text: Vec<u8> = b"the quick brown fox jumps over the lazy dog; ".iter().cycle().take(400).copied().collect();
    let random: Vec<u8> = (0..300).map(|_| rng.byte()).collect();
    let mixed: Vec<u8> = (0..400u32).map(|i| if i % 7 < 4 { (i / 7) as u8 } else { rng.byte() }).collect();
    vec![Vec::new(), vec![7], zeros, text, random, mixed]
}

fn seeds(out: &mut Vec<Vec<u8>>) {
    for data in data_kinds() {
        for level in [0u32, 1, 6, 9] {
            out.push([&[0u8][..], &deflate_compress(&data, level)].concat());
            out.push([&[1u8][..], &zlib_compress(&data, level)].concat());
            out.push([&[2u8][..], &gzip_compress(&data, level)].concat());
        }
    }
    // A stored block, a fixed-Huffman block and a dynamic header cut short.
    out.push(vec![0, 0x01, 0x03, 0x00, 0xfc, 0xff, b'a', b'b', b'c']);
    out.push(vec![0, 0x4b, 0x4c, 0x4a, 0x06, 0x00]);
    out.push(vec![0, 0x05, 0xc0, 0x81, 0x00]);
}

const DICT: &[&[u8]] = &[&[0x78, 0x9c], &[0x78, 0x01], &[0x1f, 0x8b, 0x08], &[0x01, 0x00, 0x00, 0xff, 0xff], &[0xff, 0xff], &[0x03, 0x00]];

static INFLATE: Target = Target { name: "inflate", run, seeds, dict: DICT, max_len: 1024, smoke_execs: INFLATE_EXECS, ..Target::BASE };
const INFLATE_REGRESS: &[(&str, &[u8])] = &[];
/// Each run decodes the stream about a dozen times; the default count, to be checked against the time budget.
const INFLATE_EXECS: u32 = 1000;

#[test]
fn fuzz_inflate() {
    makepad_fuzz::run(&INFLATE, INFLATE_REGRESS)
}

//! Fuzz target for the voice path a peer's datagrams reach: the packet header, the raw sample
//! decoder, and the jitter ring with its playout, driven with fuzzed sequence numbers.
//!
//! Seeds are built here with the crate's own writers; nothing is read from disk.
//!
//! After the header and decoder checks, the rest of the input drives one `JitterRing` and one
//! `Playout` as records, until the bytes end:
//!
//!   op u8 | seq u16 | n u8 | n samples (2 bytes each, cut short at the end of the input)
//!
//! `op` low 2 bits: 0 insert, 1 insert as silence, 2 take, 3 render; the next two bits pick how
//! `seq` is made: 0 as is, 1 near the ring's newest, 2 just under u32::MAX (the wrap), 3 the top
//! of the range.
//!
//! The ring's oracle: a `take` that returns audio or silence returns exactly the frame last
//! accepted for that sequence number (its length, and for audio its samples), never another
//! frame's. `queued` is not bounded by the ring: after an insert that was too far ahead it counts
//! up to the sender's newest sequence number until the reader resynchronises (its doc: "an upper
//! bound: holes count").
//!
//! Two more targets cover the call's voice codec:
//! - `adpcm`: `adpcm_decode_into` into outputs of several lengths. Its doc: `None` for malformed
//!   input or insufficient space, else the sample count the header gives (`adpcm_decode`'s length).
//!   The bytes also drive `adpcm_encode`, and decoding that gives the count that went in.
//! - `ogg_page`: `ogg_page_open` on raw bytes (the payload is a slice of the input), and the
//!   round trip of `ogg_page` from fields taken from the bytes.

use makepad_fuzz::Target;
use makepad_teamtalk::codec::{adpcm_decode, adpcm_decode_into, adpcm_encode, ogg_page, ogg_page_open, AdpcmState};
use makepad_teamtalk::jitter::{Insert, JitterRing, Playout, PlayoutConfig, Take, RING};
use std::collections::BTreeMap;
use makepad_teamtalk::wire::{self, Codec, Header, MAX_FRAME, MAX_PACKET};

const MAX_LEN: usize = 2048;

fn check_header(bytes: &[u8]) -> usize {
    let Ok((header, payload)) = Header::parse(bytes) else { return 0 };
    assert!(usize::from(header.frames) <= MAX_FRAME, "a parsed header has at most MAX_FRAME frames: {}", header.frames);
    assert_eq!(payload.len(), bytes.len() - wire::HEADER_LEN, "the payload is what follows the header");
    let mut round = [0u8; wire::HEADER_LEN];
    header.write(&mut round);
    assert_eq!(&round[..], &bytes[..wire::HEADER_LEN], "a header writes back to the bytes it was read from");
    let mut out = [0i16; MAX_FRAME];
    for len in [0, 1, MAX_FRAME] {
        let n = wire::decode_raw_i16(payload, &mut out[..len]);
        assert!(n <= len, "decode_raw_i16 wrote {n} samples into {len}");
        assert!(n <= payload.len() / 2, "decode_raw_i16 read {n} samples from {} bytes", payload.len());
    }
    if header.codec == Codec::RawI16 && !header.is_silence() && !header.is_hello() && !header.is_bye() {
        assert_eq!(payload.len(), usize::from(header.frames) * 2, "a raw packet's payload is its frame count in samples");
    }
    header.frames as usize
}

fn run(bytes: &[u8]) {
    check_header(bytes);
    let ring = JitterRing::new();
    let mut playout = Playout::new(PlayoutConfig::default());
    let mut out = [0f32; MAX_FRAME];
    // What the ring holds by sequence number, as far as this script knows: (silent, samples).
    let mut held: BTreeMap<u32, (bool, Vec<i16>)> = BTreeMap::new();
    let mut at = 0;
    while at + 4 <= bytes.len() {
        let (op, raw, n) = (bytes[at], u16::from_be_bytes([bytes[at + 1], bytes[at + 2]]), usize::from(bytes[at + 3]));
        at += 4;
        let end = (at + n * 2).min(bytes.len());
        let samples: Vec<i16> = bytes[at..end].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        at = end;
        let seq = match (op >> 2) & 3 {
            0 => u32::from(raw),
            1 => ring.newest_seq().wrapping_add(u32::from(raw % 64)).wrapping_sub(16),
            2 => u32::MAX - u32::from(raw % 64),
            _ => u32::MAX / 2 + u32::from(raw),
        };
        match op & 3 {
            0 | 1 => {
                // A packet's frame is 0 to MAX_FRAME samples; the ring clamps a longer one.
                if ring.insert(seq, &samples, op & 3 == 1) == Insert::Accepted {
                    // An accepted frame takes its slot, whichever frame held it before.
                    held.retain(|&other, _| other as usize % RING != seq as usize % RING);
                    held.insert(seq, (op & 3 == 1, samples[..samples.len().min(MAX_FRAME)].to_vec()));
                }
            }
            2 => {
                let mut taken = [0f32; MAX_FRAME];
                let result = ring.take(seq, &mut taken);
                // Missing is never wrong here: the playout or a resynchronisation may have taken it.
                let known = held.remove(&seq);
                match result {
                    Take::Audio(len) => {
                        let (silent, samples) = known.expect("take returns audio only for a frame that was accepted");
                        assert!(!silent && samples.len() == len, "take returns the accepted frame's audio: {len} samples, accepted {} (silent {silent})", samples.len());
                        assert!(samples.iter().zip(&taken).all(|(&s, &v)| v == s as f32 * (1.0 / 32767.0)), "take returns the accepted frame's samples");
                    }
                    Take::Silence(len) => {
                        let (silent, samples) = known.expect("take returns silence only for a frame that was accepted");
                        assert!(silent && samples.len() == len, "take returns the accepted silence: {len} samples, accepted {} (silent {silent})", samples.len());
                    }
                    Take::Missing => {}
                }
            }
            _ => {
                playout.wants_render(&ring);
                for _ in 0..(n % 8) + 1 {
                    let v = playout.next_sample(&ring);
                    assert!(v.is_finite(), "next_sample is finite: {v}");
                }
                playout.render(&ring, 44_100.0, &mut out[..64]);
                assert!(out[..64].iter().all(|v| v.is_finite()), "a rendered block is finite");
            }
        }
    }
}

fn header(codec: Codec, flags: u8, seq: u32) -> Header {
    Header { codec, channel: 1, flags, frames: 0, room: 0xa5a5_0000_ffff_1234, sender: 0x1122_3344_5566_7788, seq, timestamp: 123_456 }
}

fn records(out: &mut Vec<u8>, ops: &[(u8, u16, &[i16])]) {
    for &(op, seq, samples) in ops {
        out.push(op);
        out.extend_from_slice(&seq.to_be_bytes());
        out.push(samples.len() as u8);
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
}

fn seeds(out: &mut Vec<Vec<u8>>) {
    let mut packet = [0u8; MAX_PACKET];
    for frames in [0usize, 1, 5, 240] {
        let samples: Vec<f32> = (0..frames).map(|i| (i as f32 * 0.1).sin()).collect();
        let len = wire::encode_raw_i16(header(Codec::RawI16, wire::flags::TALK_START, 4_000_000_000), &samples, &mut packet);
        out.push(packet[..len].to_vec());
        // The same packet with a driver script after it.
        let mut with = packet[..len].to_vec();
        records(&mut with, &[(0, 1, &[1, -2, 3]), (0, 2, &[4]), (2, 1, &[]), (3, 0, &[]), (1, 3, &[]), (3, 5, &[])]);
        out.push(with);
    }
    for (codec, flags) in [(Codec::RawI16, wire::flags::SILENCE), (Codec::RawI16, wire::flags::HELLO), (Codec::Ogg, wire::flags::BYE)] {
        let mut h = header(codec, flags, 7);
        h.frames = if flags == wire::flags::SILENCE { 240 } else { 0 };
        let mut bytes = [0u8; wire::HEADER_LEN];
        h.write(&mut bytes);
        out.push(bytes.to_vec());
    }
    let mut ogg = [0u8; wire::HEADER_LEN + 3];
    Header { frames: 3, ..header(Codec::Ogg, 0, 9) }.write(&mut ogg);
    out.push(ogg.to_vec());
    // A script of its own: in order, a gap, a repeat, a late one, the wrap and a far jump.
    let frame = [100i16; 8];
    let mut script = Vec::new();
    records(&mut script, &[
        (0, 10, &frame), (0, 11, &frame), (3, 0, &[]), (0, 13, &frame), (0, 13, &frame), (2, 10, &[]),
        (0, 5, &frame), (0, 80, &frame), (3, 1, &[]), (3, 2, &[]), (0 | 8, 0xffff, &frame), (0 | 8, 1, &frame),
        (1 | 4, 0, &[]), (2 | 4, 2, &[]), (0 | 12, 7, &frame), (3 | 12, 0, &[]),
    ]);
    out.push(script);
}

const DICT: &[&[u8]] = &[b"TT", &[1], &[0], &[wire::flags::SILENCE], &[wire::flags::HELLO], &[wire::flags::TALK_START], &[wire::flags::BYE], &[0xff, 0xff, 0xff, 0xff], &[0x03, 0xc0]];

static JITTER: Target = Target { name: "jitter", run, seeds, dict: DICT, max_len: MAX_LEN, smoke_execs: JITTER_EXECS, ..Target::BASE };
const JITTER_REGRESS: &[(&str, &[u8])] = &[
    ("a take of sequence number u32::MAX, the empty-slot marker, after its slot was freed (stale frame)",
     b"\x00\x00\x1f\x01\x64\x00\x02\x00\x1f\x00\x0a\x00\x00\x00"),
];
/// A run builds a ring of 32 slots of 960 samples and a playout, and renders a few blocks: the
/// default count keeps it well under the time budget.
const JITTER_EXECS: u32 = 1000;

#[test]
fn fuzz_jitter() {
    makepad_fuzz::run(&JITTER, JITTER_REGRESS)
}

// ---------------------------------------------------------------------------------------------
// adpcm

fn run_adpcm(bytes: &[u8]) {
    // The input as a payload. The count a payload promises is `adpcm_decode`'s length.
    let pcm = adpcm_decode(bytes);
    let count = pcm.as_ref().map(|pcm| pcm.len());
    let mut big = vec![0i16; count.unwrap_or(0).max(MAX_FRAME)];
    for len in [0, 1, MAX_FRAME, count.unwrap_or(0), count.unwrap_or(0).saturating_sub(1)] {
        let out = &mut big[..len];
        match (adpcm_decode_into(bytes, out), &pcm) {
            (Some(n), Some(pcm)) => {
                assert!(len >= pcm.len(), "a decode into {len} samples succeeded for a payload of {}", pcm.len());
                assert_eq!(n, pcm.len(), "a decode into {len} samples returns the count the header gives");
                assert!(out[..n].iter().zip(pcm).all(|(&s, &f)| f32::from(s) / 32768.0 == f), "decode_into's samples are adpcm_decode's");
            }
            (Some(n), None) => panic!("decode_into returned {n} for a payload adpcm_decode refuses"),
            (None, Some(pcm)) => assert!(len < pcm.len(), "a decode into {len} samples refused a payload of {} (insufficient space is the only reason)", pcm.len()),
            (None, None) => {}
        }
    }
    // Encode what the bytes say: bits, a state, and samples in the bytes' own order.
    let Some((&head, rest)) = bytes.split_first() else { return };
    let samples: Vec<f32> = rest.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect();
    let mut state = AdpcmState::default();
    let encoded = adpcm_encode(&mut state, head % 5, &samples);
    let decoded = adpcm_decode(&encoded).expect("a payload adpcm_encode wrote decodes");
    assert_eq!(decoded.len(), samples.len(), "encode then decode keeps the sample count");
    assert!(decoded.iter().all(|v| v.is_finite() && v.abs() <= 1.0), "decoded samples are finite and in range");
}

fn adpcm_seeds(out: &mut Vec<Vec<u8>>) {
    for (bits, n) in [(2u8, 0usize), (2, 7), (3, 20), (4, 1), (4, 480)] {
        let samples: Vec<f32> = (0..n).map(|i| (i as f32 * 0.3).sin() * 0.7).collect();
        let mut state = AdpcmState::default();
        out.push(adpcm_encode(&mut state, bits, &samples));
        // The same samples as the raw bytes the encode half reads.
        let mut raw = vec![bits];
        for s in &samples {
            raw.extend_from_slice(&((s * 32767.0) as i16).to_le_bytes());
        }
        out.push(raw);
    }
    // A header that promises more samples than the bytes hold.
    out.push(vec![b'V', 4, 0, 0, 0, 0, 0xff, 0xff, 1, 2, 3]);
}

const ADPCM_DICT: &[&[u8]] = &[b"V", &[2], &[3], &[4], &[88], &[89], &[0xff, 0xff], &[0xe0, 0x01]];

static ADPCM: Target = Target { name: "adpcm", run: run_adpcm, seeds: adpcm_seeds, dict: ADPCM_DICT, max_len: MAX_LEN, smoke_execs: ADPCM_EXECS, ..Target::BASE };
const ADPCM_REGRESS: &[(&str, &[u8])] = &[];
/// A run decodes at most 65535 samples a few times; the default count stays inside the budget.
const ADPCM_EXECS: u32 = 1000;

#[test]
fn fuzz_adpcm() {
    makepad_fuzz::run(&ADPCM, ADPCM_REGRESS)
}

// ---------------------------------------------------------------------------------------------
// ogg_page

fn run_ogg_page(bytes: &[u8]) {
    if let Some((serial, seq, granule, payload)) = ogg_page_open(bytes) {
        let (start, end) = (bytes.as_ptr() as usize, bytes.as_ptr() as usize + bytes.len());
        let at = payload.as_ptr() as usize;
        assert!(at >= start && at + payload.len() <= end, "an opened page's payload is a slice of the input");
        assert_eq!(ogg_page_open(&ogg_page(serial, seq, granule, payload)), Some((serial, seq, granule, payload)), "a page opened, written again and opened gives the same fields");
    }
    // Fields from the bytes: serial, seq, granule, then the payload.
    if bytes.len() >= 16 {
        let serial = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let seq = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let granule = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let payload = &bytes[16..];
        // A payload over 254 * 255 bytes does not fit one page's segment table.
        if payload.len() <= 254 * 255 {
            let page = ogg_page(serial, seq, granule, payload);
            assert_eq!(ogg_page_open(&page), Some((serial, seq, granule, payload)), "a page written opens to the fields it was written from");
        }
    }
}

fn ogg_page_seeds(out: &mut Vec<Vec<u8>>) {
    for (seq, len) in [(0u32, 0usize), (0, 5), (1, 254), (2, 255), (3, 600)] {
        let payload: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
        out.push(ogg_page(0xdead_beef, seq, 1 << 40, &payload));
        let mut fields = 0x1234_5678u32.to_le_bytes().to_vec();
        fields.extend_from_slice(&seq.to_le_bytes());
        fields.extend_from_slice(&(len as u64).to_le_bytes());
        fields.extend_from_slice(&payload);
        out.push(fields);
    }
}

const OGG_PAGE_DICT: &[&[u8]] = &[b"OggS", &[0, 2], &[255], &[0xff, 0xff, 0xff, 0xff]];

static OGG_PAGE: Target = Target { name: "ogg_page", run: run_ogg_page, seeds: ogg_page_seeds, dict: OGG_PAGE_DICT, max_len: MAX_LEN, smoke_execs: OGG_PAGE_EXECS, ..Target::BASE };
const OGG_PAGE_REGRESS: &[(&str, &[u8])] = &[];
/// A run is a CRC over a few hundred bytes, twice: the default count.
const OGG_PAGE_EXECS: u32 = 1000;

#[test]
fn fuzz_ogg_page() {
    makepad_fuzz::run(&OGG_PAGE, OGG_PAGE_REGRESS)
}

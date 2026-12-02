//! Fuzz targets for what a peer's datagrams reach during a call, after the seal opens:
//! - `call_wire`: the clear header, the voice and video bodies and the feedback sections. Every
//!   successful read writes back and reads again to the same fields.
//! - `reassembly`: a sequence of video fragments fed to one `Receiver`. Every frame it puts
//!   out was made of whole fragments, and its length is the sum of their payloads.
//!
//! - `share_audio`: a shared app's Opus datagram, checked on arrival and decoded into its ring.
//!
//! Seeds are built here with the crate's own writers; nothing is read from disk.

use std::collections::BTreeMap;

use makepad_call::driver::share_audio::{read_payload, ShareSound, ShareSoundCounts, ShareSoundDecoder, ShareStreamEncoder, OPUS_V1, PACKET, PER_DATAGRAM, RATE};
use makepad_call::video::{Frame, Receiver, Wants};
use makepad_call::wire::{self, Fragment, Header, NackRange, Section, Voice, MAX_FRAGMENT};
use makepad_fuzz::Target;

const MAX_LEN: usize = 1300;

// ---------------------------------------------------------------------------------------------
// call_wire

fn run_wire(bytes: &[u8]) {
    let body = match Header::parse(bytes) {
        Some((header, sealed)) => {
            assert!(header.stream <= 0x0f && header.flags & wire::stream_flags::RESERVED == 0, "a parsed header has a stream id and no reserved bit: {header:?}");
            assert_eq!(sealed.len(), bytes.len() - 7, "the sealed part starts at the sequence");
            assert!(header.seq < 1 << 48, "a sequence is 48 bits");
            sealed
        }
        None => bytes,
    };
    // The plaintext readers take the bytes whole, and the rest of a header as well.
    for plain in [bytes, body, bytes.get(1..).unwrap_or(&[])] {
        round_trip_voice(plain);
        round_trip_fragment(plain);
        round_trip_feedback(plain);
    }
}

fn round_trip_voice(plain: &[u8]) {
    let Some(voice) = Voice::read(plain) else { return };
    assert_eq!(voice.payload.len() + wire::VOICE_HEADER, plain.len(), "a voice frame is its header and payload");
    let mut out = Vec::new();
    voice.write(&mut out);
    assert_eq!(Voice::read(&out), Some(voice), "voice: a frame read back is the frame written");
    assert_eq!(out, plain, "voice: write is read's inverse");
}

fn round_trip_fragment(plain: &[u8]) {
    let Some(frag) = Fragment::read(plain) else { return };
    assert!(frag.index < frag.count && !frag.payload.is_empty(), "a read fragment has an index inside its count and a payload");
    let mut out = Vec::new();
    frag.write(&mut out);
    assert_eq!(Fragment::read(&out), Some(frag), "fragment: a fragment read back is the fragment written");
    assert_eq!(out, plain, "fragment: write is read's inverse");
}

fn round_trip_feedback(plain: &[u8]) {
    let Some(sections) = wire::read_feedback(plain) else { return };
    let mut out = Vec::new();
    wire::write_feedback(&sections, &mut out);
    assert_eq!(wire::read_feedback(&out), Some(sections), "feedback: sections read back are the sections written");
}

fn datagram(hop: u16, src: u16, stream: u8, flags: u8, key_id: u8, seq: u64, body: &[u8]) -> Vec<u8> {
    let mut d = Vec::new();
    Header::begin(&mut d, hop, &Header::aad(src, stream, flags, key_id));
    d.extend_from_slice(&seq.to_be_bytes()[2..]);
    d.extend_from_slice(body);
    d.extend_from_slice(&[0xa5; wire::TAG]);
    d
}

fn feedback_bytes(sections: &[Section]) -> Vec<u8> {
    let mut out = Vec::new();
    wire::write_feedback(sections, &mut out);
    out
}

fn wire_seeds(out: &mut Vec<Vec<u8>>) {
    use wire::{stream, stream_flags, video_flags, voice_flags};
    let mut body = Vec::new();
    Voice { flags: voice_flags::TALK_START, seq: 77, capture_us: 1 << 40, payload: b"adpcm" }.write(&mut body);
    out.push(datagram(7, 0xbeef, stream::VOICE, stream_flags::TALKING, 3, 0x1234_5678, &body));
    out.push(body.clone());
    Voice { flags: voice_flags::SILENT, seq: 0, capture_us: 0, payload: &[] }.write(&mut body);
    out.push(body.clone());
    for (key, index, count, key_id) in [(true, 0, 4, 0), (false, 3, 4, 200)] {
        let flags = if key { video_flags::KEY } else { 0 };
        Fragment { flags, frame: 9, base: u16::from(!key), index, count, capture_us: 123, payload: &[7; 100] }.write(&mut body);
        let start = if key { stream_flags::KEY_START } else { stream_flags::FRAME_END };
        out.push(datagram(1, 2, stream::CAMERA_HIGH, start, key_id, 5, &body));
        out.push(body.clone());
    }
    let sections = [
        vec![Section::Arrivals { base: 65530, report_time: 123_456, ages: vec![12, wire::NOT_SEEN, 0, 400] }],
        vec![Section::Nack(vec![
            NackRange { src: 1, stream: stream::CAMERA_HIGH, key_id: 3, first: (1 << 47) + 5, count: 2 },
            NackRange { src: 2, stream: stream::SHARE, key_id: 200, first: 0, count: 255 },
        ])],
        vec![Section::Key(vec![(1, stream::CAMERA_HIGH), (2, stream::SHARE)])],
        vec![Section::Head { stream: stream::SHARE, key_id: 3, frame: u32::MAX, next: 1 << 48 }],
        vec![],
    ];
    for sections in &sections {
        let bytes = feedback_bytes(sections);
        out.push(datagram(2, 9, stream::FEEDBACK, 0, 130, 1, &bytes));
        out.push(bytes);
    }
    let all: Vec<Section> = sections.iter().flatten().cloned().collect();
    out.push(feedback_bytes(&all));
    // An unknown section type, then a known one.
    out.push(vec![0, 200, 0, 2, 1, 2, 3, 0, 3, 0, 9, 2]);
}

const WIRE_DICT: &[&[u8]] = &[
    &[wire::MEDIA_BYTE],
    &[wire::stream::VOICE],
    &[wire::stream::CAMERA_LOW],
    &[wire::stream::CAMERA_HIGH],
    &[wire::stream::SHARE],
    &[wire::stream::SHARE_AUDIO],
    &[wire::stream::FEEDBACK],
    &[wire::stream_flags::KEY_START],
    &[wire::stream_flags::FRAME_END],
    &[wire::stream_flags::TALKING],
    &[wire::stream_flags::RESERVED],
    &[wire::voice_flags::SILENT],
    &[wire::voice_flags::TALK_START],
    &[wire::video_flags::KEY],
    &[1], &[2], &[3], &[4], &[5],
    &[0xff, 0xff],
];

static CALL_WIRE: Target = Target { name: "call_wire", run: run_wire, seeds: wire_seeds, dict: WIRE_DICT, max_len: MAX_LEN, smoke_execs: WIRE_EXECS, ..Target::BASE };
const CALL_WIRE_REGRESS: &[(&str, &[u8])] = &[];
/// Each run is a few short parses and writes: cheap, so the default count.
const WIRE_EXECS: u32 = 1000;

#[test]
fn fuzz_call_wire() {
    makepad_fuzz::run(&CALL_WIRE, CALL_WIRE_REGRESS)
}

#[test]
fn a_bad_voice_payload_leaves_a_hole_and_resets_the_decoder() {
    use makepad_call::driver::voice::{voice_in, VoiceDecoder};
    use makepad_teamtalk::jitter::{JitterRing, Take};
    let (mut input, frames) = voice_in(std::time::Instant::now(), Default::default(), Default::default());
    let tone = std::array::from_fn::<_, 320, _>(|i| 0.3 * (i as f32 * std::f32::consts::TAU / 32.0).sin());
    let mut packet = Vec::new();
    input.push_mono(16_000.0, &tone);
    frames.pop(&mut packet).unwrap();
    let mut code3 = vec![packet[0] | 3, 1];
    code3.extend_from_slice(&packet[1..]);
    let mut decoder = VoiceDecoder::default();
    let ring = JitterRing::new();
    let mut slot = [0.0; makepad_teamtalk::MAX_FRAME];
    let mut reference = slot;
    let mut seq = 0;
    // Empty, stereo, 10 ms, two 10 ms frames (960 samples total), malformed count.
    for bad in [&[][..], &[0xbc, 1], &[0xb0, 1], &[0xb1, 1, 2], &[0xbb, 0]] {
        assert!(!decoder.insert(&ring, seq, 0, &code3).bad);
        assert!(decoder.insert(&ring, seq + 1, 0, bad).bad);
        assert_eq!(ring.take(seq + 1, &mut slot), Take::Missing);
        seq += 2;
        assert!(!decoder.insert(&ring, seq, 0, &packet).bad);
        let fresh = JitterRing::new();
        VoiceDecoder::default().insert(&fresh, seq, 0, &packet);
        assert_eq!(fresh.take(seq, &mut reference), Take::Audio(960));
        assert_eq!(ring.take(seq, &mut slot), Take::Audio(960));
        assert_eq!(slot[..960], reference[..960]);
        seq += 1;
    }
    // A different valid mono 20 ms CELT configuration.
    assert!(!decoder.insert(&ring, seq, 0, &[0xf8]).bad);
}

// ---------------------------------------------------------------------------------------------
// reassembly
//
// The input is one byte choosing the stream (camera low, camera high, share or a plain 2), then
// records until the bytes end:
//
//   key_id u8 | seq u16 | now_ms u16 | flags u8 | frame u8 | base u8 | index u8 | count u8 |
//   capture_ms u16 | len u8 | payload (len bytes, cut short at the end of the input)
//
// An `index` or `count` byte of 255 means u16::MAX (the widest bitmap and index), `seq` is
// shifted left by 3 for a key id with its top bit set (a wider reach), and `now` and `capture`
// are scaled to microseconds. Frames are 0..=255, so frame numbers never wrap and a frame's
// fragments can be told apart by number alone.

const RECORD: usize = 13;
const STREAMS: [u8; 4] = [wire::stream::CAMERA_LOW, wire::stream::CAMERA_HIGH, wire::stream::SHARE, 2];

struct Record {
    key_id: u8,
    seq: u64,
    now: u64,
    flags: u8,
    frame: u32,
    base: u16,
    index: u16,
    count: u16,
    capture_us: u64,
    payload: Vec<u8>,
}

fn wide(byte: u8) -> u16 {
    if byte == 255 { u16::MAX } else { u16::from(byte) }
}

fn records(bytes: &[u8]) -> Vec<Record> {
    let mut out = Vec::new();
    let mut at = 1;
    while at + RECORD <= bytes.len() {
        let r = &bytes[at..at + RECORD];
        let len = usize::from(r[RECORD - 1]).min(bytes.len() - at - RECORD);
        let seq = u64::from(u16::from_be_bytes([r[1], r[2]]));
        out.push(Record {
            key_id: r[0],
            seq: if r[0] & 0x80 != 0 { seq << 3 } else { seq },
            now: u64::from(u16::from_be_bytes([r[3], r[4]])) * 1000,
            flags: r[5],
            frame: u32::from(r[6]),
            base: u16::from(r[7]),
            index: wide(r[8]),
            count: wide(r[9]),
            capture_us: u64::from(u16::from_be_bytes([r[10], r[11]])) * 1000,
            payload: bytes[at + RECORD..at + RECORD + len].to_vec(),
        });
        at += RECORD + len;
    }
    out
}

/// The fragments the receiver may hold of one frame: its count, and the length of the payload
/// at each index (the first to arrive, a repeat is dropped).
#[derive(Default)]
struct Held {
    count: u16,
    lens: BTreeMap<u16, usize>,
}

fn run_reassembly(bytes: &[u8]) {
    let Some(&first) = bytes.first() else { return };
    let mut receiver = Receiver::new(1, STREAMS[usize::from(first) % STREAMS.len()]);
    let mut held: BTreeMap<u32, Held> = BTreeMap::new();
    let mut delivered: Option<u32> = None;
    let mut out: Vec<Frame> = Vec::new();
    let mut wants = Wants::default();
    for r in records(bytes) {
        // What the receiver accepts: a frame it has not handed on, an index inside the count,
        // a payload that fits a fragment, the count its first fragment gave, and a new index.
        let accepted = delivered.is_none_or(|d| r.frame != d && r.frame.wrapping_sub(d) < u32::MAX / 2)
            && r.index < r.count
            && r.payload.len() <= MAX_FRAGMENT;
        if accepted {
            let entry = held.entry(r.frame).or_insert_with(|| Held { count: r.count, lens: BTreeMap::new() });
            if entry.count == r.count {
                entry.lens.entry(r.index).or_insert(r.payload.len());
            }
        }
        let frag = Fragment { flags: r.flags, frame: r.frame, base: r.base, index: r.index, count: r.count, capture_us: r.capture_us, payload: &r.payload };
        out.clear();
        receiver.take(r.key_id, r.seq, &frag, r.now, &mut out);
        for frame in out.drain(..) {
            let entry = held.remove(&frame.frame).unwrap_or_else(|| panic!("frame {} came out and no fragment of it went in", frame.frame));
            assert_eq!(entry.lens.len(), usize::from(entry.count), "frame {} came out with {} of its {} fragments", frame.frame, entry.lens.len(), entry.count);
            let total: usize = entry.lens.values().sum();
            assert_eq!(frame.data.len(), total, "frame {}: its length is the sum of its fragments' payloads", frame.frame);
            delivered = Some(frame.frame);
            receiver.recycle(frame.data);
        }
        // A newly delivered key can also have skipped older buffered frames.
        held.retain(|&frame, _| receiver.holds_frame(frame));
        // A call polls between datagrams, which can expire buffered frames.
        if r.seq % 4 == 0 {
            wants.nacks.clear();
            receiver.poll(r.now.saturating_add(r.capture_us), 40_000, &mut wants);
            held.retain(|&frame, _| receiver.holds_frame(frame));
        }
    }
}

/// One record, as the layout above says.
fn record(out: &mut Vec<u8>, key_id: u8, seq: u16, now_ms: u16, f: &Fragment) {
    out.push(key_id);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&now_ms.to_be_bytes());
    out.extend_from_slice(&[f.flags, f.frame as u8, f.base as u8, f.index as u8, f.count as u8]);
    out.extend_from_slice(&((f.capture_us / 1000) as u16).to_be_bytes());
    out.push(f.payload.len() as u8);
    out.extend_from_slice(f.payload);
}

fn reassembly_seeds(out: &mut Vec<Vec<u8>>) {
    use makepad_call::video::fragments;
    use wire::video_flags::KEY;
    let au: Vec<u8> = (0..90u32).map(|b| (b * 7) as u8).collect();
    // `fragments` cuts at MAX_FRAGMENT, so cut into three by hand for small seeds.
    let parts: Vec<Fragment> = au.chunks(30).enumerate().map(|(i, c)| Fragment { flags: KEY, frame: 0, base: 0, index: i as u16, count: 3, capture_us: 0, payload: c }).collect();
    assert_eq!(parts.len(), 3, "three fragments of a key frame");
    assert_eq!(fragments(&au, 0, 0, true, 0).count(), 1, "the crate's own cut of a small unit is one fragment");
    for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
        let mut bytes = vec![1u8];
        for (n, i) in order.into_iter().enumerate() {
            record(&mut bytes, 0, i as u16, n as u16, &parts[i]);
        }
        out.push(bytes);
    }
    // A key frame, a delta that follows it, a repeat, a wrong count, and a late frame.
    let delta = Fragment { flags: 0, frame: 1, base: 1, index: 0, count: 1, capture_us: 33, payload: &[9; 20] };
    let wrong = Fragment { count: 4, index: 1, ..parts[1] };
    let mut bytes = vec![0u8];
    for (i, p) in parts.iter().enumerate() {
        record(&mut bytes, 0, i as u16, 0, p);
    }
    record(&mut bytes, 0, 3, 1, &delta);
    record(&mut bytes, 0, 1, 2, &parts[1]);
    record(&mut bytes, 0, 4, 2, &wrong);
    record(&mut bytes, 0, 5, 3, &Fragment { frame: 0, ..delta });
    out.push(bytes);
    // A share, a gap in the sequence, a key id with its top bit set, and the widest count.
    let mut bytes = vec![2u8];
    record(&mut bytes, 200, 100, 0, &parts[2]);
    record(&mut bytes, 200, 3, 400, &parts[0]);
    record(&mut bytes, 1, 0, 0, &Fragment { index: 255, count: 255, ..parts[0] });
    out.push(bytes);
}

const REASSEMBLY_DICT: &[&[u8]] = &[&[0], &[1], &[2], &[3], &[255], &[0x80], &[0xff, 0xff], &[wire::video_flags::KEY]];

static REASSEMBLY: Target = Target { name: "reassembly", run: run_reassembly, seeds: reassembly_seeds, dict: REASSEMBLY_DICT, max_len: MAX_LEN, smoke_execs: REASSEMBLY_EXECS, ..Target::BASE };
const REASSEMBLY_REGRESS: &[(&str, &[u8])] = &[
    ("The model kept an expired frame's fragment count when its number was reused.",
     b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x000\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x000\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x01\x00\x00\x00"),
    ("The model kept an expired delta's payload length when its number was reused.",
     b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x1e\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x01\x00\x00\x1f\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x000\x00\xe5\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00'\x01\x00\x00\x01\x00\x00\x00"),
];
/// A run feeds a few dozen small fragments and polls; a count of 65535 reserves a 1 KiB bitmap
/// per frame, so the default count stays well under the time budget.
const REASSEMBLY_EXECS: u32 = 1000;

#[test]
fn fuzz_reassembly() {
    makepad_fuzz::run(&REASSEMBLY, REASSEMBLY_REGRESS)
}

// ---------------------------------------------------------------------------------------------
// share_audio
//
fn run_share_audio(bytes: &[u8]) {
    let observe = || {
        let sound = ShareSound::default();
        if sound.arrive(1_000, 700, bytes) {
            ShareSoundDecoder::new().receive(0, true, bytes, &sound);
        }
        (sound.counts(), sound.arrival_base_us(), sound.ring.synced_read_seq())
    };
    let result = observe();
    if read_payload(bytes).is_none() {
        assert_eq!(result, (ShareSoundCounts { bad: 1, ..Default::default() }, None, None),
            "a refused envelope changes only the bad count");
    }
    assert_eq!(observe(), result, "a second listener gets the same counts and arrival");
}

fn share_audio_seeds(out: &mut Vec<Vec<u8>>) {
    let mut packets = std::collections::VecDeque::new();
    let pcm: Vec<i16> = (0..2 * PACKET * PER_DATAGRAM * 3).map(|i| (((i / 2) as f32 * 0.05 + (i % 2) as f32).sin() * 8000.0) as i16).collect();
    ShareStreamEncoder::new().push(RATE, 0, 5_000_000_000, &pcm, 1 << 1, 0, &mut packets);
    for packet in &packets {
        out.push(packet.payloads[1].clone());
    }
    assert!(!out.is_empty(), "the encoder made a datagram of the tone");
    // A frame cut short, and a frame count over what the bytes hold.
    let first = packets[0].payloads[1].clone();
    out.push(first[..first.len() / 2].to_vec());
    let mut more = first.clone();
    more[1] = 8;
    out.push(more);
}

const SHARE_AUDIO_DICT: &[&[u8]] = &[&[OPUS_V1], &[0xfc], &[9]];

static SHARE_AUDIO: Target = Target { name: "share_audio", run: run_share_audio, seeds: share_audio_seeds, dict: SHARE_AUDIO_DICT, max_len: MAX_LEN, smoke_execs: SHARE_AUDIO_EXECS, ..Target::BASE };
const SHARE_AUDIO_REGRESS: &[(&str, &[u8])] = &[];
/// Exercise up to eight laced packets per input.
const SHARE_AUDIO_EXECS: u32 = 1000;

#[test]
fn fuzz_share_audio() {
    makepad_fuzz::run(&SHARE_AUDIO, SHARE_AUDIO_REGRESS)
}

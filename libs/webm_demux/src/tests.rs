use crate::ebml::{read_element_id, read_vint_signed, read_vint_size};
use crate::{
    split_laced_frames, WebmCodec, WebmColor, WebmError, WebmEvent, WebmStreamParser,
};

// ---- tiny EBML encoder helpers for synthetic test streams ----

fn write_id(out: &mut Vec<u8>, id: u32) {
    let bytes = id.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
    out.extend_from_slice(&bytes[start..]);
}

fn write_vint_size(out: &mut Vec<u8>, size: u64) {
    if size < 0x7f {
        out.push(0x80 | size as u8);
    } else if size < 0x3fff {
        let v = 0x4000 | size as u16;
        out.extend_from_slice(&v.to_be_bytes());
    } else if size < 0x001f_ffff {
        let v = 0x0020_0000 | size as u32;
        out.extend_from_slice(&v.to_be_bytes()[1..]);
    } else {
        let v = 0x1000_0000 | size as u32;
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn elem(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_id(&mut out, id);
    write_vint_size(&mut out, payload.len() as u64);
    out.extend_from_slice(payload);
    out
}

fn elem_unknown(id: u32) -> Vec<u8> {
    let mut out = Vec::new();
    write_id(&mut out, id);
    out.push(0xff); // 1-byte unknown size VINT (all 1s)
    out
}

fn elem_uint(id: u32, val: u64) -> Vec<u8> {
    let b = val.to_be_bytes();
    let start = b.iter().position(|&x| x != 0).unwrap_or(7);
    elem(id, &b[start..])
}

fn elem_sint(id: u32, val: i64) -> Vec<u8> {
    elem(id, &val.to_be_bytes())
}

fn elem_f64(id: u32, val: f64) -> Vec<u8> {
    elem(id, &val.to_be_bytes())
}

fn ebml_header(doc_type: &[u8]) -> Vec<u8> {
    elem(0x1A45_DFA3, &elem(0x4282, doc_type))
}

fn simple_block(track_num: u8, rel_ts: i16, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vec![0x80 | track_num];
    body.extend_from_slice(&rel_ts.to_be_bytes());
    body.push(flags);
    body.extend_from_slice(payload);
    elem(0xA3, &body)
}

fn raw_block(track_num: u8, rel_ts: i16, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vec![0x80 | track_num];
    body.extend_from_slice(&rel_ts.to_be_bytes());
    body.push(flags);
    body.extend_from_slice(payload);
    elem(0xA1, &body)
}

#[test]
fn webm_streaming_vp9_av1_opus_vorbis_byte_by_byte() {
    let mut stream = Vec::new();
    stream.extend(ebml_header(b"webm"));
    // Unknown-size Segment (mandatory for live/streaming WebM!)
    stream.extend(elem_unknown(0x1853_8067));
    // Void element to verify O(1) incremental skip!
    stream.extend(elem(0xEC, &[0x55; 64]));
    // Info: TimestampScale = 1_000_000 (1ms), Duration = 5000.0 (5s)
    let info = [elem_uint(0x2AD7_B1, 1_000_000), elem_f64(0x4489, 5000.0)].concat();
    stream.extend(elem(0x1549_A966, &info));

    // Tracks: V_VP9 (+ Colour), V_AV1, A_OPUS (+ CodecDelay/SeekPreRoll), A_VORBIS
    let colour = [
        elem_uint(0x55B1, 9),  // BT.2020 matrix
        elem_uint(0x55B2, 10), // 10-bit
        elem_uint(0x55B9, 1),  // broadcast/limited
        elem_uint(0x55BA, 16), // PQ
        elem_uint(0x55BB, 9),  // BT.2020 primaries
    ]
    .concat();
    let vp9_track = elem(
        0xAE,
        &[
            elem_uint(0xD7, 1),
            elem_uint(0x83, 1),
            elem(0x86, b"V_VP9"),
            elem_uint(0x23E3_83, 33_333_333),
            elem(
                0xE0,
                &[elem_uint(0xB0, 1920), elem_uint(0xBA, 1080), elem(0x55B0, &colour)].concat(),
            ),
        ]
        .concat(),
    );
    let av1_track = elem(
        0xAE,
        &[
            elem_uint(0xD7, 2),
            elem_uint(0x83, 1),
            elem(0x86, b"V_AV1"),
            elem(0x63A2, &[0x81, 0x08, 0x0c, 0x00]),
            elem(0xE0, &[elem_uint(0xB0, 3840), elem_uint(0xBA, 2160)].concat()),
        ]
        .concat(),
    );
    let opus_track = elem(
        0xAE,
        &[
            elem_uint(0xD7, 3),
            elem_uint(0x83, 2),
            elem(0x86, b"A_OPUS"),
            elem(0x63A2, b"OpusHead..."),
            elem_uint(0x23E3_83, 20_000_000),
            elem_uint(0x56AA, 6_500_000),  // 6.5 ms CodecDelay
            elem_uint(0x56BB, 80_000_000), // 80 ms SeekPreRoll
            elem(0xE1, &[elem_f64(0xB5, 48_000.0), elem_uint(0x9F, 2)].concat()),
        ]
        .concat(),
    );
    let vorbis_track = elem(
        0xAE,
        &[
            elem_uint(0xD7, 4),
            elem_uint(0x83, 2),
            elem(0x86, b"A_VORBIS"),
            elem(0x63A2, &[2, 1, 1, 0x01, 0x03, 0x05]),
            elem(0xE1, &[elem_f64(0xB5, 44_100.0), elem_uint(0x9F, 2)].concat()),
        ]
        .concat(),
    );
    stream.extend(elem(
        0x1654_AE6B,
        &[vp9_track, av1_track, opus_track, vorbis_track].concat(),
    ));

    // Cluster 1 (unknown size!): Timestamp = 1000 ms
    stream.extend(elem_unknown(0x1F43_B675));
    stream.extend(elem_uint(0xE7, 1000));
    // 1. VP9 keyframe SimpleBlock at rel_ts = 0
    stream.extend(simple_block(1, 0, 0x80, b"VP9_KEY"));
    // 2. AV1 BlockGroup (no ReferenceBlock -> keyframe!) with BlockDuration=40ms & DiscardPadding=5_000_000 ns
    let bg = [
        raw_block(2, 33, 0x00, b"AV1_KEY"),
        elem_uint(0x9B, 40),
        elem_sint(0x75A2, 5_000_000),
    ]
    .concat();
    stream.extend(elem(0xA0, &bg));
    // 3. Opus Xiph-laced SimpleBlock (lacing=1 -> flags=0x82): 3 frames of sizes 3, 2, 4
    let xiph_payload = [
        &[2u8, 3, 2][..], // count-1=2, len0=3, len1=2, len2=remaining(4)
        b"AAA",
        b"BB",
        b"CCCC",
    ]
    .concat();
    stream.extend(simple_block(3, 0, 0x82, &xiph_payload));
    // 4. Vorbis fixed-laced SimpleBlock (lacing=2 -> flags=0x84): 2 frames of 3 bytes each
    let fixed_payload = [&[1u8][..], b"111", b"222"].concat();
    stream.extend(simple_block(4, 20, 0x84, &fixed_payload));
    // 5. Opus EBML-laced SimpleBlock (lacing=3 -> flags=0x86): 3 frames of sizes 4, 2 (delta -2), 5
    // First size = 4 (0x84), signed delta -2 => raw = -2 + 63 = 61 => VINT = 0x80 | 61 = 0xbd
    let ebml_payload = [&[2u8, 0x84, 0xbd][..], b"EEEE", b"FF", b"GGGGG"].concat();
    stream.extend(simple_block(3, 60, 0x86, &ebml_payload));

    // Cluster 2 (terminates unknown-size Cluster 1!): Timestamp = 2000 ms, BlockGroup WITH ReferenceBlock (not keyframe!)
    stream.extend(elem_unknown(0x1F43_B675));
    stream.extend(elem_uint(0xE7, 2000));
    let bg_delta = [
        raw_block(1, 0, 0x00, b"VP9_P"),
        elem_sint(0xFB, -33),
    ]
    .concat();
    stream.extend(elem(0xA0, &bg_delta));

    // Feed 7 bytes at a time AND verify identical result to 1 byte at a time!
    for chunk_size in [7usize, 1usize, stream.len()] {
        let mut parser = WebmStreamParser::new();
        let mut events = Vec::new();
        for chunk in stream.chunks(chunk_size) {
            events.extend(parser.push(chunk).expect("streaming webm push"));
        }

        // Expect 1 InitSegment + 1 (VP9) + 1 (AV1) + 3 (Xiph) + 2 (Fixed) + 3 (EBML) + 1 (Cluster 2 VP9_P) = 12 events!
        assert_eq!(events.len(), 12, "chunk_size={chunk_size}");
        let WebmEvent::InitSegment(init) = &events[0] else {
            panic!("expected InitSegment");
        };
        assert_eq!(init.timestamp_scale_ns, 1_000_000);
        assert_eq!(init.duration_ns, Some(5_000_000_000));
        assert_eq!(init.tracks.len(), 4);
        assert_eq!(init.tracks[0].codec, WebmCodec::Vp9);
        assert_eq!(
            init.tracks[0].color,
            Some(WebmColor {
                matrix_coefficients: 9,
                range: 1,
                transfer: 16,
                primaries: 9,
                bits_per_channel: 10,
            })
        );
        assert_eq!(init.tracks[1].codec, WebmCodec::Av1);
        assert_eq!((init.tracks[1].pixel_width, init.tracks[1].pixel_height), (3840, 2160));
        assert_eq!(init.tracks[2].codec, WebmCodec::Opus);
        assert_eq!(init.tracks[2].codec_delay_ns, 6_500_000);
        assert_eq!(init.tracks[2].seek_pre_roll_ns, 80_000_000);
        assert_eq!(init.tracks[3].codec, WebmCodec::Vorbis);
        assert_eq!(init.tracks[3].sampling_frequency, 44_100);

        let pkt = |idx: usize| match &events[idx] {
            WebmEvent::Packet(p) => p,
            other => panic!("expected packet at {idx}, got {other:?}"),
        };
        assert_eq!((pkt(1).track_number, pkt(1).pts_ns, pkt(1).is_keyframe), (1, 1_000_000_000, true));
        assert_eq!(pkt(1).bytes, b"VP9_KEY");

        assert_eq!(
            (pkt(2).track_number, pkt(2).pts_ns, pkt(2).duration_ns, pkt(2).discard_padding_ns, pkt(2).is_keyframe),
            (2, 1_033_000_000, 40_000_000, 5_000_000, true)
        );
        assert_eq!(pkt(2).bytes, b"AV1_KEY");

        // Xiph lace (3 frames)
        assert_eq!(pkt(3).bytes, b"AAA");
        assert_eq!(pkt(3).pts_ns, 1_000_000_000);
        assert_eq!(pkt(4).bytes, b"BB");
        assert_eq!(pkt(4).pts_ns, 1_020_000_000);
        assert_eq!(pkt(5).bytes, b"CCCC");
        assert_eq!(pkt(5).pts_ns, 1_040_000_000);

        // Fixed lace (2 frames)
        assert_eq!(pkt(6).bytes, b"111");
        assert_eq!(pkt(7).bytes, b"222");

        // EBML lace (3 frames)
        assert_eq!(pkt(8).bytes, b"EEEE");
        assert_eq!(pkt(9).bytes, b"FF");
        assert_eq!(pkt(10).bytes, b"GGGGG");

        // Cluster 2 non-keyframe
        assert_eq!((pkt(11).track_number, pkt(11).pts_ns, pkt(11).is_keyframe), (1, 2_000_000_000, false));
        assert_eq!(pkt(11).bytes, b"VP9_P");
    }
}

#[test]
fn webm_rejects_encrypted_content_encryption_and_hostile_vints() {
    // 1. ContentEncodings -> ContentEncoding -> ContentEncryption (0x5035) => Err(Encrypted)
    let enc_track = elem(
        0xAE,
        &[
            elem_uint(0xD7, 1),
            elem_uint(0x83, 1),
            elem(0x86, b"V_VP9"),
            elem(
                0x6D80,
                &elem(
                    0x6240,
                    &[elem_uint(0x5033, 1), elem(0x5035, &[0u8; 8])].concat(),
                ),
            ),
        ]
        .concat(),
    );
    let encrypted_webm = [
        ebml_header(b"webm"),
        elem_unknown(0x1853_8067),
        elem(0x1654_AE6B, &enc_track),
    ]
    .concat();
    let mut p = WebmStreamParser::new();
    assert_eq!(p.push(&encrypted_webm), Err(WebmError::Encrypted));

    // 2. Non-WebM DocType rejected with NotWebm
    let mut p = WebmStreamParser::new();
    assert_eq!(p.push(&ebml_header(b"unknown")), Err(WebmError::NotWebm));

    // 3. Zero VINT and reserved all-1s Element IDs rejected cleanly
    assert!(matches!(read_element_id(&[0x00]), Err(WebmError::Malformed(_))));
    assert!(matches!(read_element_id(&[0x08, 1, 2, 3, 4]), Err(WebmError::Malformed(_))));
    assert!(matches!(read_element_id(&[0xFF]), Err(WebmError::Malformed(_))));
    assert!(matches!(read_vint_size(&[0x00]), Err(WebmError::Malformed(_))));
    assert_eq!(read_element_id(&[0x1A, 0x45]), Ok(None)); // truncated 4-byte ID waits
    assert_eq!(read_vint_size(&[0x40]), Ok(None)); // truncated 2-byte size waits
    assert_eq!(read_vint_signed(&[0xbf]), Ok(Some((0, 1)))); // 63 - 63 = 0

    // 4. Huge element size (size = u64::MAX - 1 via 8-byte VINT) on Tracks rejected immediately!
    let mut huge = [ebml_header(b"webm"), elem_unknown(0x1853_8067)].concat();
    write_id(&mut huge, 0x1654_AE6B); // Tracks
    // 8-byte VINT = 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe (= 2^56 - 2, way over 32 MiB!)
    huge.extend_from_slice(&[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe]);
    let mut p = WebmStreamParser::new();
    assert_eq!(p.push(&huge), Err(WebmError::TooLarge));

    // 5. Hostile Xiph lace with 100k 0xFF continuation bytes rejected with bounded memory & zero panic!
    let mut hostile_xiph = vec![10u8];
    hostile_xiph.resize(100_000, 0xFF);
    assert!(matches!(
        split_laced_frames(&hostile_xiph, 1),
        Err(WebmError::Malformed(_))
    ));
    // Indivisible fixed lace rejected cleanly!
    assert!(matches!(
        split_laced_frames(&[2, 1, 2, 3, 4], 2),
        Err(WebmError::Malformed(_))
    ));
    // Negative EBML lace delta rejected cleanly!
    assert!(matches!(
        split_laced_frames(&[2, 0x81, 0x80, 0, 0, 0, 0], 3),
        Err(WebmError::Malformed(_))
    ));

    // 6. Deterministic pseudo-random fuzzing over hostile inputs: zero panics!
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for case in 0..256 {
        let len = (case * 17) % 256;
        let mut junk = Vec::with_capacity(len);
        for _ in 0..len {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            junk.push((seed >> 32) as u8);
        }
        let mut parser = WebmStreamParser::new();
        let _ = parser.push(&junk);
        parser.reset_parser_state();
    }
}

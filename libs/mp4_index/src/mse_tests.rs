use crate::codecs::parse_mse_audio_entry;
use crate::tests::{avc1, bx, full, u32s, with_matrix};
use crate::{
    ColorBox, Mp4Error, MseMp4Parser, MseParseEvent, MseSidxEntry, MseTrackCodec, MseVideoCodec,
    Rotation, TrackOrientation,
};

fn flagged(kind: &[u8; 4], flags: u32, payload: &[u8]) -> Vec<u8> {
    bx(kind, &[flags.to_be_bytes().as_slice(), payload].concat())
}

fn ftyp_dash() -> Vec<u8> {
    bx(b"ftyp", b"iso5\0\0\0\x01iso5dashmp41")
}

fn mse_trak(
    id: u32,
    handler: &[u8; 4],
    timescale: u32,
    width: u32,
    height: u32,
    sample_entry: Vec<u8>,
) -> Vec<u8> {
    let mut tkhd = vec![0u8; 80];
    tkhd[8..12].copy_from_slice(&id.to_be_bytes());
    tkhd[72..76].copy_from_slice(&(width << 16).to_be_bytes());
    tkhd[76..80].copy_from_slice(&(height << 16).to_be_bytes());
    let mdhd = full(b"mdhd", 0, &u32s(&[0, 0, timescale, 0, 0]));
    let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], handler, &[0u8; 12], b"\0"].concat());
    let stsd = full(b"stsd", 0, &[u32s(&[1]), sample_entry].concat());
    let stbl = bx(b"stbl", &stsd);
    let mdia = bx(b"mdia", &[mdhd, hdlr, bx(b"minf", &stbl)].concat());
    bx(b"trak", &[flagged(b"tkhd", 1, &tkhd), mdia].concat())
}

fn mse_moov(tracks: &[(u32, Vec<u8>, u32, u32, u32)], duration_ticks: u32) -> Vec<u8> {
    let mut mvhd = u32s(&[0, 0, 1000, duration_ticks]);
    mvhd.extend_from_slice(&[0u8; 80]);
    let mut body = full(b"mvhd", 0, &mvhd);
    let mut mvex = Vec::new();
    for (id, trak, def_dur, def_size, def_flags) in tracks {
        body.extend_from_slice(trak);
        mvex.extend(full(
            b"trex",
            0,
            &u32s(&[*id, 1, *def_dur, *def_size, *def_flags]),
        ));
    }
    body.extend(bx(b"mvex", &mvex));
    bx(b"moov", &body)
}

fn visual_entry(fourcc: &[u8; 4], w: u16, h: u16, children: &[Vec<u8>]) -> Vec<u8> {
    let mut entry = vec![0u8; 78];
    entry[24..26].copy_from_slice(&w.to_be_bytes());
    entry[26..28].copy_from_slice(&h.to_be_bytes());
    for c in children {
        entry.extend_from_slice(c);
    }
    bx(fourcc, &entry)
}

fn audio_entry(fourcc: &[u8; 4], channels: u16, rate: u32, children: &[Vec<u8>]) -> Vec<u8> {
    let mut entry = vec![0u8; 28];
    entry[16..18].copy_from_slice(&channels.to_be_bytes());
    entry[24..28].copy_from_slice(&(rate << 16).to_be_bytes());
    for c in children {
        entry.extend_from_slice(c);
    }
    bx(fourcc, &entry)
}

fn mp4a_aac_lc() -> Vec<u8> {
    let mut dec = vec![0u8; 13];
    dec[0] = 0x40;
    dec[1] = 0x15;
    dec.extend_from_slice(&[5, 2, 0x11, 0x90]); // 48 kHz stereo AAC-LC
    let mut es = vec![0, 1, 0, 4, dec.len() as u8];
    es.extend(dec);
    es.extend_from_slice(&[6, 1, 2]);
    let mut desc = vec![3, es.len() as u8];
    desc.extend(es);
    audio_entry(b"mp4a", 2, 48_000, &[full(b"esds", 0, &desc)])
}

fn opus_entry() -> Vec<u8> {
    // dOps: version=0, channels=2, pre_skip=312, rate=48000, gain=-256 (-1 dB), family=0
    let mut dops = vec![0u8, 2];
    dops.extend_from_slice(&312u16.to_be_bytes());
    dops.extend_from_slice(&48_000u32.to_be_bytes());
    dops.extend_from_slice(&(-256i16 as u16).to_be_bytes());
    dops.push(0);
    audio_entry(b"Opus", 2, 48_000, &[bx(b"dOps", &dops)])
}

fn vp09_entry() -> Vec<u8> {
    // vpcC v1: profile=0, level=41, bit_depth=10 (0xa0), chroma=1 (0x02), full_range=0,
    // primaries=9 (BT.2020), transfer=16 (PQ), matrix=9 (BT.2020), init_len=0
    let vpcc = full(b"vpcC", 1, &[0, 41, (10 << 4) | (1 << 1), 9, 16, 9, 0, 0]);
    let mut colr = b"nclx".to_vec();
    colr.extend_from_slice(&9u16.to_be_bytes());
    colr.extend_from_slice(&16u16.to_be_bytes());
    colr.extend_from_slice(&9u16.to_be_bytes());
    colr.push(0x80); // full_range = true in colr
    visual_entry(b"vp09", 1920, 1080, &[vpcc, bx(b"colr", &colr)])
}

fn av01_entry() -> Vec<u8> {
    // av1C: marker=1|ver=1 (0x81), profile=0|level=8 (0x08), tier=0|high_bd=1|12bit=0|mono=0|subx=1|suby=1 (0x4c), pad=0, seq OBU
    let av1c = bx(b"av1C", &[0x81, 0x08, 0x4c, 0x00, 0x0a, 0x02, 0xaa, 0xbb]);
    visual_entry(b"av01", 3840, 2160, &[av1c])
}

fn avc3_empty_avcc() -> Vec<u8> {
    // avcC with 0 SPS and 0 PPS (valid for avc3 in-band parameter sets!)
    let avcc = bx(b"avcC", &[1, 0x64, 0x00, 0x28, 0xff, 0xe0, 0x00]);
    visual_entry(b"avc3", 1280, 720, &[avcc])
}

fn build_fragment(
    track_id: u32,
    tfdt_v1: u64,
    samples: &[(u32, u32, i32, &[u8])], // (dur, flags, cts, payload)
) -> Vec<u8> {
    let mut mdat_payload = Vec::new();
    for (_, _, _, bytes) in samples {
        mdat_payload.extend_from_slice(bytes);
    }
    let make_moof = |data_offset: u32| {
        // trun v1: flags 0x000f01 (data_offset + dur + size + flags + cts)
        let mut trun_body = u32s(&[samples.len() as u32, data_offset]);
        for (dur, flags, cts, bytes) in samples {
            trun_body.extend_from_slice(&dur.to_be_bytes());
            trun_body.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            trun_body.extend_from_slice(&flags.to_be_bytes());
            trun_body.extend_from_slice(&(*cts as u32).to_be_bytes());
        }
        let traf = bx(
            b"traf",
            &[
                flagged(b"tfhd", 0x020000, &u32s(&[track_id])), // default-base-is-moof
                full(b"tfdt", 1, &tfdt_v1.to_be_bytes()),
                flagged(b"trun", 0x0100_0f01, &trun_body),
            ]
            .concat(),
        );
        bx(b"moof", &[full(b"mfhd", 0, &u32s(&[1])), traf].concat())
    };
    let moof_len = make_moof(0).len() as u32;
    [make_moof(moof_len + 8), bx(b"mdat", &mdat_payload)].concat()
}

#[test]
fn mp4_mse_parses_avc1_vp09_av01_mp4a_opus_init_and_fragments() {
    let traks = [
        (1, mse_trak(1, b"vide", 90_000, 640, 360, avc1()), 3000, 0, 0),
        (2, mse_trak(2, b"vide", 90_000, 1280, 720, avc3_empty_avcc()), 3000, 0, 0),
        (3, mse_trak(3, b"vide", 90_000, 1920, 1080, vp09_entry()), 3000, 0, 0),
        (4, mse_trak(4, b"vide", 90_000, 3840, 2160, av01_entry()), 3000, 0, 0),
        (5, mse_trak(5, b"soun", 48_000, 0, 0, mp4a_aac_lc()), 1024, 0, 0),
        (6, mse_trak(6, b"soun", 48_000, 0, 0, opus_entry()), 960, 0, 0),
    ];
    let init_bytes = [ftyp_dash(), mse_moov(&traks, 10_000)].concat();

    // 64-bit tfdt > u32::MAX + negative signed CTS on B-frame!
    let base_dts = (u64::from(u32::MAX) + 90_000) / 90_000 * 90_000;
    let frag_video = build_fragment(
        3,
        base_dts,
        &[
            (3000, 0x0200_0000, 3000, b"KEYFRAME"), // depends_on=2, sync=true
            (3000, 0x0101_0000, -3000, b"BFRAME"),  // depends_on=1, non_sync=true, negative cts
        ],
    );
    let frag_opus = build_fragment(6, 48_000 * 10, &[(960, 0x0001_0000, 0, b"OPUS_PKT")]);
    let stream = [init_bytes, frag_video, frag_opus].concat();

    // Feed ONE BYTE AT A TIME across push() calls!
    let mut parser = MseMp4Parser::new();
    let mut events = Vec::new();
    for byte in &stream {
        events.extend(parser.push(std::slice::from_ref(byte)).expect("1-byte streaming push"));
    }

    assert_eq!(events.len(), 3, "expected 1 init + 2 sample batches");
    let MseParseEvent::InitSegment(init) = &events[0] else {
        panic!("expected InitSegment");
    };
    assert_eq!(init.movie_timescale, 1000);
    assert_eq!(init.duration_ticks, Some(10_000));
    assert_eq!(init.tracks.len(), 6);

    // Track 1: avc1
    assert!(matches!(
        &init.tracks[0].codec,
        MseTrackCodec::Video {
            codec: MseVideoCodec::H264 { sps, pps, nal_length_size: 4 },
            width: 640,
            height: 360,
            ..
        } if sps.len() == 1 && pps.len() == 1
    ));
    // Track 2: avc3 with empty SPS/PPS allowed
    assert!(matches!(
        &init.tracks[1].codec,
        MseTrackCodec::Video {
            codec: MseVideoCodec::H264 { sps, pps, nal_length_size: 4 },
            width: 1280,
            height: 720,
            ..
        } if sps.is_empty() && pps.is_empty()
    ));
    // Track 3: vp09 + vpcC + colr
    match &init.tracks[2].codec {
        MseTrackCodec::Video {
            codec: MseVideoCodec::Vp9(cfg),
            width,
            height,
            color,
            ..
        } => {
            assert_eq!((*width, *height), (1920, 1080));
            assert_eq!((cfg.profile, cfg.level, cfg.bit_depth, cfg.chroma_subsampling), (0, 41, 10, 1));
            assert_eq!(
                *color,
                Some(ColorBox {
                    primaries: 9,
                    transfer: 16,
                    matrix: 9,
                    full_range: true,
                })
            );
        }
        other => panic!("expected vp09, got {other:?}"),
    }
    // Track 4: av01 + av1C
    match &init.tracks[3].codec {
        MseTrackCodec::Video {
            codec: MseVideoCodec::Av1(cfg),
            width,
            height,
            ..
        } => {
            assert_eq!((*width, *height), (3840, 2160));
            assert_eq!((cfg.profile, cfg.level, cfg.tier, cfg.bit_depth), (0, 8, 0, 10));
            assert!(cfg.chroma_subsampling_x && cfg.chroma_subsampling_y);
            assert_eq!(cfg.config_obus, vec![0x0a, 0x02, 0xaa, 0xbb]);
        }
        other => panic!("expected av01, got {other:?}"),
    }
    // Track 5: mp4a AAC-LC
    assert!(matches!(
        &init.tracks[4].codec,
        MseTrackCodec::Aac(aac) if aac.sample_rate == 48_000 && aac.channels == 2
    ));
    // Track 6: Opus dOps
    match &init.tracks[5].codec {
        MseTrackCodec::Opus(op) => {
            assert_eq!((op.channels, op.pre_skip, op.input_sample_rate, op.output_gain), (2, 312, 48_000, -256));
        }
        other => panic!("expected Opus, got {other:?}"),
    }

    // Check video fragment samples (64-bit tfdt + signed negative CTS + sync flags).
    let MseParseEvent::Samples(vs) = &events[1] else {
        panic!("expected video samples");
    };
    assert_eq!(vs.len(), 2);
    let expected_dts0 = ((i128::from(base_dts) * 1_000_000_000) / 90_000) as i64;
    let one_frame_ns = (3000i128 * 1_000_000_000 / 90_000) as i64;
    assert_eq!(vs[0].track_id, 3);
    assert_eq!(vs[0].dts_ns, expected_dts0);
    assert_eq!(vs[0].pts_ns, expected_dts0 + one_frame_ns);
    assert!(vs[0].is_keyframe);
    assert_eq!(vs[0].bytes, b"KEYFRAME");

    assert_eq!(vs[1].dts_ns, expected_dts0 + one_frame_ns);
    assert_eq!(vs[1].pts_ns, expected_dts0); // dts + (-3000) == base_dts!
    assert!(!vs[1].is_keyframe);
    assert_eq!(vs[1].bytes, b"BFRAME");

    // Check Opus audio sample (audio always marked keyframe for MSE splicing).
    let MseParseEvent::Samples(as_) = &events[2] else {
        panic!("expected opus samples");
    };
    assert_eq!(as_.len(), 1);
    assert_eq!(as_[0].track_id, 6);
    assert_eq!(as_[0].pts_ns, 10_000_000_000);
    assert_eq!(as_[0].duration_ns, 20_000_000);
    assert!(as_[0].is_keyframe, "audio frames must be marked keyframe");
    assert_eq!(as_[0].bytes, b"OPUS_PKT");
}

#[test]
fn mp4_mse_reads_the_track_orientation() {
    let init = mse_moov(&[(1, mse_trak(1, b"vide", 90_000, 640, 360, avc1()), 3000, 4, 0)], 0);
    let mut p = MseMp4Parser::new();
    p.push(&with_matrix(init, [0, -(1 << 16), 1 << 16, 0])).unwrap();
    assert!(matches!(
        p.init_segment().unwrap().tracks[0].codec,
        MseTrackCodec::Video {
            width: 640,
            height: 360,
            orientation: TrackOrientation { rotation: Rotation::Deg270, mirrored: false },
            ..
        }
    ));
}

#[test]
fn mp4_mse_allows_out_of_order_seek_and_abr_reinit() {
    let mut parser = MseMp4Parser::new();
    let init_360p = [
        ftyp_dash(),
        mse_moov(
            &[(1, mse_trak(1, b"vide", 90_000, 640, 360, avc1()), 3000, 0, 0)],
            60_000,
        ),
    ]
    .concat();
    let ev0 = parser.push(&init_360p).unwrap();
    assert!(matches!(ev0[0], MseParseEvent::InitSegment(_)));

    // Push fragment at t = 30s.
    let f30 = build_fragment(1, 30 * 90_000, &[(3000, 0x0200_0000, 0, b"T30")]);
    let ev1 = parser.push(&f30).unwrap();
    let MseParseEvent::Samples(s30) = &ev1[0] else {
        panic!("expected T30");
    };
    assert_eq!(s30[0].pts_ns, 30_000_000_000);

    // Push fragment at t = 5s (backward seek!).
    let f5 = build_fragment(1, 5 * 90_000, &[(3000, 0x0200_0000, 0, b"T05")]);
    let ev2 = parser.push(&f5).unwrap();
    let MseParseEvent::Samples(s5) = &ev2[0] else {
        panic!("expected T05");
    };
    assert_eq!(s5[0].pts_ns, 5_000_000_000);
    assert_eq!(s5[0].bytes, b"T05");

    // ABR quality switch: new moov at 1920x1080 + fragment at t = 10s.
    let init_1080p = [
        ftyp_dash(),
        mse_moov(
            &[(1, mse_trak(1, b"vide", 90_000, 1920, 1080, vp09_entry()), 3000, 0, 0)],
            60_000,
        ),
    ]
    .concat();
    let f10 = build_fragment(1, 10 * 90_000, &[(3000, 0x0200_0000, 0, b"HD10")]);
    let ev3 = parser.push(&[init_1080p, f10].concat()).unwrap();
    assert_eq!(ev3.len(), 2);
    match &ev3[0] {
        MseParseEvent::InitSegment(init) => {
            assert!(matches!(
                init.tracks[0].codec,
                MseTrackCodec::Video {
                    width: 1920,
                    height: 1080,
                    ..
                }
            ));
        }
        other => panic!("expected updated InitSegment, got {other:?}"),
    }
    let MseParseEvent::Samples(s10) = &ev3[1] else {
        panic!("expected HD10");
    };
    assert_eq!(s10[0].pts_ns, 10_000_000_000);
    assert_eq!(s10[0].bytes, b"HD10");
}

#[test]
fn mp4_mse_rejects_encrypted_entries_and_plays_clear_ones_beside_pssh() {
    // 1. encv + sinf
    let encv = visual_entry(b"encv", 640, 360, &[bx(b"sinf", &[0; 16])]);
    let moov_encv = mse_moov(&[(1, mse_trak(1, b"vide", 90_000, 640, 360, encv), 3000, 0, 0)], 0);
    let mut p = MseMp4Parser::new();
    assert_eq!(p.push(&moov_encv), Err(Mp4Error::Encrypted));

    // 2. enca + sinf
    let enca = audio_entry(b"enca", 2, 48_000, &[bx(b"sinf", &[0; 16])]);
    let moov_enca = mse_moov(&[(1, mse_trak(1, b"soun", 48_000, 0, 0, enca), 1024, 0, 0)], 0);
    let mut p = MseMp4Parser::new();
    assert_eq!(p.push(&moov_enca), Err(Mp4Error::Encrypted));

    // 3. A clear entry name with a protection box inside is still encrypted
    let sinf = visual_entry(b"avc1", 640, 360, &[bx(b"sinf", &[0; 16])]);
    let moov_sinf = mse_moov(&[(1, mse_trak(1, b"vide", 90_000, 640, 360, sinf), 3000, 0, 0)], 0);
    let mut p = MseMp4Parser::new();
    assert_eq!(p.push(&moov_sinf), Err(Mp4Error::Encrypted));

    // 4. Clear avc1 inside moov that also carries a pssh box
    let mut moov_pssh_payload = Vec::new();
    let mut mvhd = u32s(&[0, 0, 1000, 0]);
    mvhd.extend_from_slice(&[0u8; 80]);
    moov_pssh_payload.extend(full(b"mvhd", 0, &mvhd));
    moov_pssh_payload.extend(mse_trak(1, b"vide", 90_000, 640, 360, avc1()));
    moov_pssh_payload.extend(full(b"pssh", 0, &[0u8; 24]));
    let moov_pssh = bx(b"moov", &moov_pssh_payload);
    let mut p = MseMp4Parser::new();
    assert!(matches!(p.push(&moov_pssh).unwrap()[..], [MseParseEvent::InitSegment(_)]));

    // 5. Top-level pssh box, then a clear moov
    let mut p = MseMp4Parser::new();
    assert_eq!(p.push(&full(b"pssh", 0, &[0u8; 24])), Ok(vec![]));
    let clear = mse_moov(&[(1, mse_trak(1, b"vide", 90_000, 640, 360, avc1()), 3000, 0, 0)], 0);
    assert!(matches!(p.push(&clear).unwrap()[..], [MseParseEvent::InitSegment(_)]));
}

#[test]
fn mp4_mse_parses_sidx_and_bounds_hostile_inputs() {
    // sidx v0: ref_id=1, timescale=90000, earliest_pts=90000 (1s), first_off=0, reserved=0, count=2
    let mut sidx_body = u32s(&[1, 90_000, 90_000, 0]);
    sidx_body.extend_from_slice(&[0, 0, 0, 2]);
    // entry 0: size=4096, dur=90000 (1s), sap=1
    sidx_body.extend(u32s(&[4096, 90_000, 0x9000_0000]));
    // entry 1: size=8192, dur=180000 (2s), sap=0
    sidx_body.extend(u32s(&[8192, 180_000, 0x0000_0000]));
    let sidx = full(b"sidx", 0, &sidx_body);
    let mut p = MseMp4Parser::new();
    let ev = p.push(&sidx).unwrap();
    assert_eq!(
        ev,
        vec![MseParseEvent::Sidx {
            earliest_pts_ns: 1_000_000_000,
            entries: vec![
                MseSidxEntry {
                    reference_size: 4096,
                    subsegment_duration_ns: 1_000_000_000,
                    starts_with_sap: true,
                },
                MseSidxEntry {
                    reference_size: 8192,
                    subsegment_duration_ns: 2_000_000_000,
                    starts_with_sap: false,
                },
            ],
        }]
    );

    // Oversized box rejected immediately without allocating 1 GiB!
    let huge = [1u32.to_be_bytes().as_slice(), b"mdat", &(1u64 << 30).to_be_bytes()].concat();
    assert_eq!(p.push(&huge), Err(Mp4Error::TooLarge));

    // Forged trun sample count rejected cleanly!
    let init = mse_moov(&[(1, mse_trak(1, b"vide", 90_000, 640, 360, avc1()), 3000, 4, 0)], 0);
    let mut p = MseMp4Parser::new();
    p.push(&init).unwrap();
    let bad_moof = bx(
        b"moof",
        &bx(
            b"traf",
            &[
                flagged(b"tfhd", 0x020000, &u32s(&[1])),
                flagged(b"trun", 0x000000, &u32s(&[u32::MAX])),
            ]
            .concat(),
        ),
    );
    assert_eq!(p.push(&bad_moof), Err(Mp4Error::TooLarge));

    // reset_parser_state clears partial trailing bytes while preserving init segment.
    p.push(&[0, 0, 0, 20, b'f', b'r', b'e', b'e']).unwrap();
    p.reset_parser_state();
    assert!(p.init_segment().is_some());

    // sidx v1 (64-bit earliest_presentation_time & first_offset)
    let mut sidx_v1 = u32s(&[1, 90_000]);
    sidx_v1.extend_from_slice(&(90_000u64 * 100_000).to_be_bytes());
    sidx_v1.extend_from_slice(&0u64.to_be_bytes());
    sidx_v1.extend_from_slice(&[0, 0, 0, 1]);
    sidx_v1.extend(u32s(&[1024, 90_000, 0x8000_0000]));
    let ev_v1 = p.push(&full(b"sidx", 1, &sidx_v1)).unwrap();
    assert_eq!(
        ev_v1,
        vec![MseParseEvent::Sidx {
            earliest_pts_ns: 100_000_000_000_000,
            entries: vec![MseSidxEntry {
                reference_size: 1024,
                subsegment_duration_ns: 1_000_000_000,
                starts_with_sap: true,
            }],
        }]
    );

    // Malformed vpcC, av1C, dOps, colr never panic and reject cleanly.
    assert!(crate::parse_vpcc(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err()); // v0 rejected
    assert!(crate::parse_vpcc(&[1, 0, 0, 0, 0, 41, 0x70, 1, 1, 1, 0, 0]).is_err()); // bit_depth=7 rejected
    assert!(crate::parse_av1c(&[0x01, 0, 0, 0]).is_err()); // marker=0 rejected
    assert!(crate::parse_av1c(&[0x82, 0, 0, 0]).is_err()); // version=2 rejected
    assert!(crate::parse_dops(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 48_000).is_err()); // channels=0 rejected
    assert!(crate::parse_dops(&[1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0], 48_000).is_err()); // version=1 rejected
    assert_eq!(crate::parse_colr(b"nclx\0\x01"), None);

    // Deterministic hostile fuzzing over MseMp4Parser::push: zero panics!
    let mut seed = 0x517c_c1b7_2722_0a95u64;
    for case in 0..256 {
        let len = (case * 19) % 256;
        let mut junk = Vec::with_capacity(len);
        for _ in 0..len {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            junk.push((seed >> 32) as u8);
        }
        let mut fp = MseMp4Parser::new();
        let _ = fp.push(&junk);
        fp.reset_parser_state();
    }
}

#[test]
fn mp4_mse_edit_lists_shift_every_timestamp() {
    // (segment_duration in 1/1000 s, media_time in the track's 90 kHz ticks)
    let shifted = |edits: &[(u32, i32)]| {
        let mut elst = u32s(&[edits.len() as u32]);
        for &(duration, media_time) in edits {
            elst.extend(u32s(&[duration, media_time as u32, 0x0001_0000]));
        }
        let trak = mse_trak(1, b"vide", 90_000, 640, 360, avc1());
        let trak = bx(b"trak", &[&trak[8..], &bx(b"edts", &full(b"elst", 0, &elst))].concat());
        let init = [ftyp_dash(), mse_moov(&[(1, trak, 9000, 0, 0)], 1000)].concat();
        let fragment = build_fragment(1, 0, &[(9000, 0x0200_0000, 9000, b"K")]);
        let mut parser = MseMp4Parser::new();
        let events = parser.push(&[init, fragment].concat()).expect("edit list stream");
        let Some(MseParseEvent::Samples(samples)) = events.last() else {
            panic!("expected samples");
        };
        (samples[0].dts_ns, samples[0].pts_ns, samples[0].duration_ns)
    };
    assert_eq!(shifted(&[(500, -1)]), (500_000_000, 600_000_000, 100_000_000));
    assert_eq!(shifted(&[(0, 9000)]), (-100_000_000, 0, 100_000_000));
    assert_eq!(shifted(&[(500, -1), (0, 9000)]), (400_000_000, 500_000_000, 100_000_000));
}

#[test]
fn mp4_mse_reads_flac_with_a_frame_ready_stream_header() {
    let mut info = vec![0x10, 0, 0x10, 0, 0, 0, 0, 0, 0, 0];
    // 44100 Hz, 2 channels, 16 bits, then a total sample count and an MD5.
    info.extend_from_slice(&((44_100u32 << 12) | (1 << 9) | (15 << 4) | 0x1).to_be_bytes());
    info.extend_from_slice(&[0, 0, 0, 5]);
    info.extend_from_slice(&[0xAB; 16]);
    let mut dfla = vec![0, 0, 0, 0, 0x80, 0, 0, 34];
    dfla.extend_from_slice(&info);
    let entry = audio_entry(b"fLaC", 2, 44_100, &[bx(b"dfLa", &dfla)]);
    let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
    stsd.extend_from_slice(&entry);
    let Ok(MseTrackCodec::Flac(flac)) = parse_mse_audio_entry(&stsd, 44_100) else { panic!("fLaC entry") };
    assert_eq!((flac.sample_rate, flac.channels, flac.header.len()), (44_100, 2, 42));
    assert_eq!(&flac.header[..8], b"fLaC\x80\0\0\x22");
    assert_eq!(flac.header[21] & 0x0f, 0, "the total sample count is cleared");
    assert!(flac.header[22..].iter().all(|&b| b == 0), "so is the rest of it and the MD5");
}

#[test]
fn mp4_mse_boxes_between_moof_and_mdat_count_in_the_sample_offsets() {
    let init = [ftyp_dash(), mse_moov(&[(1, mse_trak(1, b"vide", 90_000, 640, 360, avc1()), 3000, 0, 0)], 60_000)].concat();
    let between = [bx(b"free", &[0; 5]), bx(b"uuid", &[7; 24])].concat();
    let samples: &[(u32, u32, i32, &[u8])] = &[(3000, 0x0200_0000, 0, b"KEY"), (3000, 0x0101_0000, 0, b"DELTA")];
    let mut moof = build_fragment(1, 0, samples);
    let mdat = moof.split_off(moof.len() - 16);
    // The offset counts from the start of the moof, so it grows with the boxes.
    let at = moof.windows(4).position(|w| w == b"trun").unwrap() + 12;
    let offset = u32::from_be_bytes(moof[at..at + 4].try_into().unwrap()) + between.len() as u32;
    moof[at..at + 4].copy_from_slice(&offset.to_be_bytes());
    let fragment = [moof, between, mdat].concat();
    for step in [fragment.len(), 7] {
        let mut parser = MseMp4Parser::new();
        parser.push(&init).unwrap();
        let events: Vec<_> = fragment.chunks(step).flat_map(|c| parser.push(c).unwrap()).collect();
        let [MseParseEvent::Samples(read)] = &events[..] else { panic!("{events:?}") };
        assert_eq!(read.iter().map(|s| &s.bytes[..]).collect::<Vec<_>>(), [&b"KEY"[..], b"DELTA"]);
    }
}

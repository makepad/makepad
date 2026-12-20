use super::*;

// ---- a tiny box builder for synthetic files
pub(super) fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

pub(super) fn full(kind: &[u8; 4], version: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![version, 0, 0, 0];
    p.extend_from_slice(payload);
    bx(kind, &p)
}

pub(super) fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

/// Two chunks: chunk 1 holds samples 0,1 at 1000; chunk 2 holds sample
/// 2 at 5000. 30 fps at timescale 90000; sample 1 is a B-frame shown
/// after sample 2 (ctts).
fn indexed_trak(handler: &[u8; 4], codec_box: Vec<u8>) -> Vec<u8> {
    let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], handler, &[0u8; 12], b"\0"].concat());
    let mut mdhd = u32s(&[0, 0, 90000, 9000]);
    mdhd.extend_from_slice(&[0, 0, 0, 0]);
    let mdhd = full(b"mdhd", 0, &mdhd);
    let mut tkhd = vec![0u8; 20 + 8 + 2 + 2 + 2 + 2 + 36];
    tkhd.extend_from_slice(&(640u32 << 16).to_be_bytes());
    tkhd.extend_from_slice(&(360u32 << 16).to_be_bytes());
    let tkhd = full(b"tkhd", 0, &tkhd);
    let stsd = full(b"stsd", 0, &[u32s(&[1]), codec_box].concat());
    let stts = full(b"stts", 0, &u32s(&[1, 3, 3000]));
    let ctts = full(b"ctts", 0, &u32s(&[3, 1, 3000, 1, 9000, 1, 3000]));
    let stss = full(b"stss", 0, &u32s(&[1, 1]));
    let stsc = full(b"stsc", 0, &u32s(&[2, 1, 2, 1, 2, 1, 1]));
    let stsz = full(b"stsz", 0, &u32s(&[0, 3, 100, 50, 70]));
    let stco = full(b"stco", 0, &u32s(&[2, 1000, 5000]));
    let stbl = bx(b"stbl", &[stsd, stts, ctts, stss, stsc, stsz, stco].concat());
    let minf = bx(b"minf", &stbl);
    let mdia = bx(b"mdia", &[mdhd, hdlr, minf].concat());
    bx(b"trak", &[tkhd, mdia].concat())
}

fn synthetic(codec_box: Vec<u8>) -> Vec<u8> {
    let trak = indexed_trak(b"vide", codec_box);
    let audio_trak = {
        let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], b"soun", &[0u8; 12], b"\0"].concat());
        bx(b"trak", &bx(b"mdia", &hdlr))
    };
    let moov = bx(b"moov", &[audio_trak, trak].concat());
    let ftyp = bx(b"ftyp", b"isom\0\0\0\0isom");
    let mdat = bx(b"mdat", &[0u8; 8000]);
    [ftyp, moov, mdat].concat()
}

fn sound_trak(timescale: u32, edits: Option<&[(i64, i64)]>, elst_version: u8) -> Vec<u8> {
    let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], b"soun", &[0u8; 12], b"\0"].concat());
    let mut mdhd = u32s(&[0, 0, timescale, timescale * 10]);
    mdhd.extend_from_slice(&[0, 0, 0, 0]);
    let mdhd = full(b"mdhd", 0, &mdhd);
    let mdia = bx(b"mdia", &[mdhd, hdlr].concat());
    let mut trak = Vec::new();
    if let Some(edits) = edits {
        let mut body = u32s(&[edits.len() as u32]);
        for (segment_duration, media_time) in edits {
            if elst_version == 1 {
                body.extend_from_slice(&(*segment_duration as u64).to_be_bytes());
                body.extend_from_slice(&media_time.to_be_bytes());
            } else {
                body.extend_from_slice(&(*segment_duration as u32).to_be_bytes());
                body.extend_from_slice(&(*media_time as i32).to_be_bytes());
            }
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
        }
        trak.extend(bx(b"edts", &full(b"elst", elst_version, &body)));
    }
    trak.extend(mdia);
    bx(b"trak", &trak)
}

fn moov_with(movie_timescale: u32, traks: &[Vec<u8>]) -> Vec<u8> {
    let mut mvhd = u32s(&[0, 0, movie_timescale, movie_timescale * 10]);
    mvhd.extend_from_slice(&[0u8; 80]);
    let mvhd = full(b"mvhd", 0, &mvhd);
    [vec![mvhd], traks.to_vec()].concat().concat()
}

#[test]
fn the_sound_tracks_edit_is_read_with_each_timescale_its_own() {
    let d = 44_100 * 3;
    let moov = moov_with(1000, &[sound_trak(44_100, Some(&[(3000, 2112)]), 0)]);
    let edit = audio_edit(&moov).unwrap().expect("an edit");
    assert_eq!(edit.media_time, 2112);
    assert_eq!(edit.segment_duration, 3000, "in the movie's timescale");
    assert_eq!(edit.media_timescale, 44_100);
    assert_eq!(edit.movie_timescale, 1000);
    assert_eq!(edit.in_samples(44_100), (2112, d as u64), "each converts with its own");
    assert_eq!(edit.in_samples(48_000), (2298, 48_000 * 3));
    let open = moov_with(1000, &[sound_trak(44_100, Some(&[(0, 2112)]), 0)]);
    assert_eq!(audio_edit(&open).unwrap().unwrap().in_samples(44_100), (2112, u64::MAX));
}

#[test]
fn a_sound_track_without_an_edit_list_and_a_file_without_sound_say_so() {
    let moov = moov_with(1000, &[sound_trak(44_100, None, 0)]);
    assert_eq!(audio_edit(&moov).unwrap(), None);
    let file = synthetic(avc1());
    let index = parse_file(&file).expect("the picture still indexes");
    assert_eq!(index.samples.len(), 3);
    let moov_only_video = {
        let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], b"vide", &[0u8; 12], b"\0"].concat());
        moov_with(600, &[bx(b"trak", &bx(b"mdia", &hdlr))])
    };
    assert_eq!(audio_edit(&moov_only_video).unwrap(), None, "no sound track, no edit");
}

#[test]
fn an_empty_edit_before_the_sound_is_skipped() {
    let moov = moov_with(1000, &[sound_trak(44_100, Some(&[(500, -1), (3000, 2112)]), 0)]);
    let edit = audio_edit(&moov).unwrap().expect("an edit");
    assert_eq!((edit.media_time, edit.segment_duration), (2112, 3000));
    let only_gaps = moov_with(1000, &[sound_trak(44_100, Some(&[(500, -1)]), 0)]);
    assert_eq!(audio_edit(&only_gaps).unwrap(), None);
}

#[test]
fn a_long_form_edit_list_reads_the_same() {
    let moov = moov_with(90_000, &[sound_trak(48_000, Some(&[(270_000, 1024)]), 1)]);
    let edit = audio_edit(&moov).unwrap().expect("an edit");
    assert_eq!(edit.in_samples(48_000), (1024, 48_000 * 3));
}

#[test]
fn a_truncated_edit_list_is_an_error_and_never_a_panic() {
    let mut moov = moov_with(1000, &[sound_trak(44_100, Some(&[(3000, 2112)]), 0)]);
    let count_at = moov.windows(4).rposition(|w| w == b"elst").unwrap() + 4 + 4;
    moov[count_at..count_at + 4].copy_from_slice(&2u32.to_be_bytes());
    assert_eq!(audio_edit(&moov), Err(Mp4Error::Malformed("elst entry")));
    let no_mvhd = sound_trak(44_100, Some(&[(3000, 2112)]), 0);
    assert_eq!(audio_edit(&no_mvhd), Err(Mp4Error::Missing("mvhd")));
}

pub(super) fn avc1() -> Vec<u8> {
    let mut entry = vec![0u8; 78];
    entry[24..26].copy_from_slice(&640u16.to_be_bytes());
    entry[26..28].copy_from_slice(&360u16.to_be_bytes());
    let sps = [0x67, 0x64, 0x00, 0x1e, 0xac];
    let pps = [0x68, 0xeb, 0xe3, 0xcb];
    let mut avcc = vec![1, 0x64, 0x00, 0x1e, 0xff, 0xe1];
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(1);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);
    entry.extend_from_slice(&bx(b"avcC", &avcc));
    bx(b"avc1", &entry)
}

#[test]
fn tracks_keep_ticks_stsd_and_edits() {
    let file = synthetic(avc1());
    let header = locate_moov(file.len() as u64, &mut |o, n| {
        Ok(file[o as usize..(o as usize + n).min(file.len())].to_vec())
    })
    .unwrap();
    let moov = &file[(header.offset + header.header_len) as usize..(header.offset + header.size.unwrap()) as usize];
    let video = children(moov)
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k == b"trak")
        .nth(1)
        .unwrap()
        .1;
    let mut trak_kids = children(video).unwrap();
    let mut elst = u32s(&[1, 600, 0]);
    elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    let edts = bx(b"edts", &full(b"elst", 0, &elst));
    let mut payload = Vec::new();
    for (kind, body) in trak_kids.drain(..) {
        payload.extend(bx(&kind, body));
    }
    payload.extend(edts);
    let mut mvhd = u32s(&[0, 0, 600, 0]);
    mvhd.extend_from_slice(&[0u8; 80]);
    let moov = [full(b"mvhd", 0, &mvhd), bx(b"trak", &payload)].concat();
    let tracks = tracks(&moov).unwrap();
    assert_eq!(tracks.len(), 1);
    let t = &tracks[0];
    assert_eq!((&t.handler, t.timescale, t.movie_timescale), (b"vide", 90000, 600));
    assert_eq!((t.width >> 16, t.height >> 16), (640, 360));
    assert_eq!(t.edits, vec![(600, 0)]);
    assert_eq!(&t.stsd[4..8], b"stsd");
    assert_eq!(t.samples.len(), 3);
    assert_eq!(
        (t.samples[1].offset, t.samples[1].size, t.samples[1].duration, t.samples[1].cts),
        (1100, 50, 3000, 9000)
    );
    assert!(t.samples[0].sync && !t.samples[1].sync);
}

/// `file` with the linear part `[a, b, c, d]` of its first (version 0) `tkhd` matrix set.
pub(super) fn with_matrix(mut file: Vec<u8>, matrix: [i32; 4]) -> Vec<u8> {
    let tkhd = file.windows(4).position(|b| b == b"tkhd").unwrap();
    // The type and the version with its flags, then the fields before the matrix.
    let at = tkhd + 8 + 20 + 16;
    for (value, offset) in matrix.into_iter().zip([0, 4, 12, 16]) {
        file[at + offset..at + offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    file
}

#[test]
fn a_tkhd_matrix_orients_the_track() {
    use Rotation::*;
    const ONE: i32 = 1 << 16;
    let turned = |rotation, mirrored| TrackOrientation { rotation, mirrored };
    for (matrix, want) in [
        ([ONE, 0, 0, ONE], turned(Deg0, false)),
        ([0, ONE, -ONE, 0], turned(Deg90, false)),
        ([-ONE, 0, 0, -ONE], turned(Deg180, false)),
        ([0, -ONE, ONE, 0], turned(Deg270, false)),
        ([-ONE, 0, 0, ONE], turned(Deg0, true)),
        ([0, -ONE, -ONE, 0], turned(Deg90, true)),
        ([ONE, 0, 0, -ONE], turned(Deg180, true)),
        ([0, ONE, ONE, 0], turned(Deg270, true)),
        // Neither a quarter turn nor a mirror: shown as coded.
        ([0, 0, 0, 0], turned(Deg0, false)),
        ([ONE, ONE, 0, ONE], turned(Deg0, false)),
        ([ONE, 0, 0, 0], turned(Deg0, false)),
    ] {
        let [a, b, c, d] = matrix;
        assert_eq!(TrackOrientation::from_matrix(a, b, c, d), want, "{matrix:?}");
        assert_eq!(parse_file(&with_matrix(synthetic(avc1()), matrix)).unwrap().orientation, want, "{matrix:?}");
    }
    let index = parse_file(&with_matrix(synthetic(avc1()), [0, ONE, -ONE, 0])).unwrap();
    assert_eq!((index.width, index.height), (640, 360), "the coded size stays");
    assert_eq!(index.orientation.display_size(index.width, index.height), (360, 640));
    assert_eq!(turned(Deg180, true).display_size(640, 360), (640, 360));
    let (fragmented, _) = fragment::tests::movie(1);
    assert_eq!(parse_file(&with_matrix(fragmented, [-ONE, 0, 0, -ONE])).unwrap().orientation, turned(Deg180, false));
}

#[test]
fn indexes_a_synthetic_file() {
    let file = synthetic(avc1());
    let index = parse_file(&file).unwrap();
    assert_eq!(index.timescale, 90000);
    assert_eq!((index.width, index.height), (640, 360));
    assert_eq!(index.samples.len(), 3);
    let s = &index.samples;
    assert_eq!((s[0].offset, s[0].size), (1000, 100));
    assert_eq!((s[1].offset, s[1].size), (1100, 50));
    assert_eq!((s[2].offset, s[2].size), (5000, 70));
    assert_eq!(s[0].dts_100ns, 0);
    assert_eq!(s[1].dts_100ns, 333_333);
    assert_eq!(s[0].pts_100ns, 0);
    assert_eq!(s[1].pts_100ns, 1_000_000);
    assert_eq!(s[2].pts_100ns, 666_666);
    assert!(s[0].sync && !s[1].sync && !s[2].sync);
    assert_eq!(index.duration_100ns, 1_000_000);
    match &index.codec {
        VideoCodec::H264 {
            sps,
            pps,
            nal_length_size,
        } => {
            assert_eq!(sps.len(), 1);
            assert_eq!(pps.len(), 1);
            assert_eq!(*nal_length_size, 4);
            assert_eq!(sps[0][0], 0x67);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(index.sync_sample_before(900_000), 0);
    assert_eq!(index.video_bytes(), 220);
    let ps = parameter_sets_annex_b(&index.codec);
    assert_eq!(&ps[..5], &[0, 0, 0, 1, 0x67]);
}

#[test]
fn aac_config_is_read_from_esds() {
    fn esds(oti: u8, config: &[u8]) -> Vec<u8> {
        let mut decoder = vec![0; 13];
        decoder[0] = oti;
        decoder[1] = 0x15;
        decoder.extend_from_slice(&[5, config.len() as u8]);
        decoder.extend_from_slice(config);
        let mut es = vec![0, 1, 0xe0, 0, 2, 1, b'x', 0, 3, 4, decoder.len() as u8];
        es.extend(decoder);
        es.extend_from_slice(&[6, 1, 2]);
        let mut encoded = vec![3, 0x80, 0x80, 0x80, es.len() as u8];
        encoded.extend(es);
        encoded
    }
    let track = |kind, descriptors: &[u8]| {
        let mut entry = vec![0; 28];
        entry[16..18].copy_from_slice(&6u16.to_be_bytes());
        entry[24..28].copy_from_slice(&(22_050u32 << 16).to_be_bytes());
        entry.extend(full(b"esds", 0, descriptors));
        indexed_trak(b"soun", bx(kind, &entry))
    };
    let parse = |descriptors: &[u8]| aac_track(&moov_with(1000, &[track(b"mp4a", descriptors)]));
    for (oti, config, object_type, rate, channels) in [
        (0x40, &[0x11, 0x90][..], 2, 48_000, 2),
        (0x66, &[0x2b, 0x11, 0x88], 5, 48_000, 2),
        (0x40, &[0xeb, 0x09, 0x88], 29, 48_000, 1),
        (0x67, &[0x11, 0x80], 2, 48_000, 6),
        (0x68, &[0x17, 0x80, 0xbb, 0x80, 0x38], 2, 96_000, 8),
        (0x40, &[0xf9, 0x48, 0x40], 42, 44_100, 2),
        (0x40, &[0x11, 0xd8], 2, 48_000, 7),
        (0x40, &[0x11, 0xe0], 2, 48_000, 8),
        (0x40, &[0x11, 0xf0], 2, 48_000, 8),
    ] {
        let aac = parse(&esds(oti, config)).unwrap().unwrap();
        assert_eq!(aac.config, config, "the decoder receives the original config");
        assert_eq!((aac.object_type, aac.sample_rate, aac.channels), (object_type, rate, channels));
        assert_eq!(aac.timescale, 90_000, "sample times stay in media ticks");
        assert_eq!(aac.samples.len(), 3);
        assert_eq!(
            (aac.samples[1].offset, aac.samples[1].size, aac.samples[1].duration),
            (1100, 50, 3000)
        );
    }
    for unread in [8u8, 9, 10, 13, 15] {
        let aac = parse(&esds(0x40, &[0x11, 0x80 | unread << 3])).unwrap().unwrap();
        assert_eq!(aac.channels, 6, "channel config {unread} takes the entry's count");
    }
    let lc = esds(0x40, &[0x11, 0x90]);
    let padded = parse(&[&lc[..], &[0]].concat()).unwrap().map(|aac| aac.sample_rate);
    assert_eq!(padded, Some(48_000), "bytes after the wanted descriptor are not read");
    let mixed = moov_with(1000, &[track(b"Opus", &[]), track(b"mp4a", &lc)]);
    assert_eq!(aac_track(&mixed), Ok(None), "only the first sound track counts");
    for mp3 in [0x69, 0x6b] {
        assert_eq!(parse(&esds(mp3, &[])), Ok(None), "MP3 in mp4a is not AAC");
    }
    assert_eq!(parse(&esds(0x40, &[0x16, 0x90])), Err(Mp4Error::Malformed("AAC frequency index")));
    assert!(matches!(parse(&lc[..lc.len() - 1]), Err(Mp4Error::Malformed(_))), "truncated ES descriptor");
    assert!(matches!(parse(&[3, 0x80, 0x80, 0x80, 0x80, 0]), Err(Mp4Error::Malformed(_))), "overlong size");
}

#[test]
fn an_hevc_movie_indexes_like_an_h264_one() {
    let avc = parse_file(&synthetic(avc1())).unwrap();
    let movie = |kind, config: &[u8]| {
        let entry = [vec![0; 78], bx(b"hvcC", config), bx(b"free", &[0; 8])].concat();
        parse_file(&synthetic(bx(kind, &entry)))
    };
    let mut config = vec![0; 23];
    config[21] = 1;
    let empty = movie(b"hev1", &config).unwrap();
    assert_eq!(
        empty.codec,
        VideoCodec::Hevc {
            vps: vec![],
            sps: vec![],
            pps: vec![],
            sei: vec![],
            nal_length_size: 2,
        },
        "hev1 may carry all parameter sets in its samples"
    );
    config[22] = 6;
    for kind in [39, 34, 32, 35, 33, 40] {
        config.extend_from_slice(&[0x80 | kind, 0, 1, 0, 2, kind << 1, 1]);
    }
    for kind in [b"hvc1", b"hev1"] {
        let index = movie(kind, &config).unwrap();
        assert_eq!(
            index.codec,
            VideoCodec::Hevc {
                vps: vec![vec![64, 1]],
                sps: vec![vec![66, 1]],
                pps: vec![vec![68, 1]],
                sei: vec![vec![78, 1], vec![80, 1]],
                nal_length_size: 2,
            }
        );
        let mut expected = Vec::new();
        for byte in [64, 66, 68, 78, 80] {
            expected.extend_from_slice(&[0, 0, 0, 1, byte, 1]);
        }
        assert_eq!(parameter_sets_annex_b(&index.codec), expected, "VPS, SPS, PPS, then both SEIs");
        assert_eq!(index.samples, avc.samples, "codec choice preserves the full sample table");
        assert_eq!(index.sync_sample_before(900_000), 0);
    }
    config.pop();
    assert!(
        matches!(movie(b"hvc1", &config), Err(Mp4Error::Malformed(_))),
        "a NAL cannot extend into the next box"
    );
    assert_eq!(parse_file(&synthetic(bx(b"hvc1", &[0; 78]))), Err(Mp4Error::Missing("hvcC")));
}

#[test]
fn a_duration_does_not_need_the_codec() {
    let entry = |kind, config_kind, config: &[u8]| {
        bx(kind, &[vec![0; 78], bx(config_kind, config)].concat())
    };
    let mut hvcc = vec![0; 22];
    hvcc.extend_from_slice(&[1, 32, 0, 1, 0, 2, 64, 1]);
    for valid in [
        avc1(),
        entry(b"hvc1", b"hvcC", &hvcc),
        entry(b"hev1", b"hvcC", &[0; 23]),
        bx(b"mp4v", &[0; 78]),
    ] {
        let file = synthetic(valid);
        assert_eq!(duration_100ns(&file), Ok(parse_file(&file).unwrap().duration_100ns));
    }
    for (broken, expected) in [
        (bx(b"hvc1", &[0; 78]), Mp4Error::Missing("hvcC")),
        (entry(b"hvc1", b"hvcC", &[1]), Mp4Error::Malformed("hvcC")),
        (bx(b"hvc1", &[0; 77]), Mp4Error::Malformed("visual sample entry")),
        (entry(b"avc1", b"avcC", &[1]), Mp4Error::Malformed("avcC")),
    ] {
        let file = synthetic(broken);
        assert_eq!(parse_file(&file).unwrap_err(), expected);
        assert_eq!(duration_100ns(&file), Ok(1_000_000), "mdhd still supplies the duration");
    }

    let mut first = indexed_trak(b"vide", entry(b"hvc1", b"hvcC", &hvcc));
    let mdhd = first.windows(4).position(|w| w == b"mdhd").unwrap();
    first[mdhd + 20..mdhd + 24].fill(0);
    let second = indexed_trak(b"vide", avc1());
    let healthy = bx(b"moov", &[first.as_slice(), &second].concat());
    assert_eq!(parse_file(&healthy).unwrap().duration_100ns, 666_666);
    assert_eq!(duration_100ns(&healthy), Ok(666_666), "prefer the first indexable track");
    let config = first.windows(4).position(|w| w == b"hvcC").unwrap();
    first[config..config + 4].copy_from_slice(b"free");
    let both = bx(b"moov", &[first.as_slice(), &second].concat());
    assert_eq!(parse_file(&both).unwrap().duration_100ns, 1_000_000);
    assert_eq!(duration_100ns(&both), Ok(1_000_000), "prefer the second, indexable track");
    let broken_second = indexed_trak(b"vide", bx(b"avc1", &[0; 78]));
    let neither = bx(b"moov", &[first.as_slice(), &broken_second].concat());
    assert!(parse_file(&neither).is_err(), "no track indexes");
    assert_eq!(duration_100ns(&neither), Ok(666_666), "fall back to the first timed track");

    for missing in ["mdhd", "stts"] {
        let mut trak = second.clone();
        let at = trak.windows(4).position(|w| w == missing.as_bytes()).unwrap();
        trak[at..at + 4].copy_from_slice(b"free");
        let file = bx(b"moov", &trak);
        let error = Mp4Error::Missing(missing);
        assert_eq!(parse_file(&file).unwrap_err(), error);
        assert_eq!(duration_100ns(&file).unwrap_err(), error, "timing needs both mdhd and the sample table");
    }
}

#[test]
fn other_codecs_are_named_not_decoded() {
    let mut entry = vec![0u8; 78];
    entry[24..26].copy_from_slice(&320u16.to_be_bytes());
    entry[26..28].copy_from_slice(&240u16.to_be_bytes());
    let file = synthetic(bx(b"mp4v", &entry));
    let index = parse_file(&file).unwrap();
    assert_eq!(index.codec, VideoCodec::Other("mp4v".into()));
}

#[test]
fn nal_splitting() {
    let sample = [0, 0, 0, 2, 0x65, 0xaa, 0, 0, 0, 1, 0x41];
    let mut out = Vec::new();
    sample_to_annex_b(&sample, 4, &mut out).unwrap();
    assert_eq!(out, vec![0, 0, 0, 1, 0x65, 0xaa, 0, 0, 0, 1, 0x41]);
    let mut out = Vec::new();
    assert!(sample_to_annex_b(&[0, 0, 0, 9, 1], 4, &mut out).is_err());
    assert!(sample_to_annex_b(&[1, 0x65], 3, &mut out).is_err());
}

#[test]
fn headers_and_hostile_input() {
    assert!(matches!(parse_box_header(b"\0\0\0\x03abcd", 0), Err(Mp4Error::Malformed(_))));
    assert!(matches!(parse_box_header(b"\0\0\0\x10\x01\x02\x03\x04", 0), Err(Mp4Error::NotMp4)));
    let h = parse_box_header(b"\0\0\0\0mdat", 7).unwrap();
    assert_eq!(h.size, None);
    assert_eq!(h.offset, 7);
    assert!(matches!(parse_file(b"hello world, not an mp4"), Err(_)));
    let mut file = synthetic(avc1());
    let cut = file.len() - 8100;
    file.truncate(cut);
    assert!(parse_file(&file).is_err());
    let (frag, _) = fragment::tests::movie(1);
    assert_eq!(parse_file(&frag).unwrap().samples.len(), 4);
    assert_eq!(parse_moov(&bx(b"mvex", &[])).unwrap_err(), Mp4Error::Fragmented);

    let mut short = bx(b"moov", &17u64.to_be_bytes());
    short[..4].copy_from_slice(&1u32.to_be_bytes());
    let child_size = Mp4Error::Malformed("child box size");
    assert_eq!(parse_moov(&short).unwrap_err(), child_size, "video index bounds each child");
    assert_eq!(tracks(&short).unwrap_err(), child_size, "track listing bounds each child");
    assert_eq!(audio_edit(&short).unwrap_err(), child_size, "audio edit bounds each child");
    assert_eq!(parse_file(&short).unwrap_err(), Mp4Error::Malformed("moov extent"), "moov must fit the file");

    let mut header = BoxHeader { kind: *b"free", offset: 8, header_len: 16, size: Some(32) };
    assert_eq!(header.payload_range(40), Some(24..40), "a box can end exactly at its container boundary");
    header.size = Some(u64::MAX);
    assert_eq!(header.payload_range(40), None, "a box end cannot wrap back into its container");
    header.size = Some((1u64 << 32) + 20);
    assert_eq!(header.payload_range(40), None, "a 64-bit size must fit before conversion to a slice index");

    let wrap = [&8u32.to_be_bytes()[..], b"free", &1u32.to_be_bytes(), b"free", &(u64::MAX - 3).to_be_bytes()].concat();
    assert_eq!(parse_moov(&wrap).unwrap_err(), child_size, "a wrapping child size is refused by the video index");
    assert_eq!(tracks(&wrap).unwrap_err(), child_size, "a wrapping child size is refused by the track listing");
    assert_eq!(audio_edit(&wrap).unwrap_err(), child_size, "a wrapping child size is refused by the audio edit");
    let far = [&1u32.to_be_bytes()[..], b"free", &(u64::MAX - 3).to_be_bytes(), &[0u8; 8]].concat();
    assert!(parse_file(&far).is_err(), "a top-level size near 2^64 ends the walk with an error");

    let mut out = Vec::new();
    assert_eq!(
        sample_to_annex_b(&2u32.to_be_bytes(), 4, &mut out),
        Err(Mp4Error::Malformed("nal length")),
        "the declared NAL must fit after the length prefix"
    );
    assert!(out.is_empty(), "an incomplete first NAL emits no start code");
}

#[test]
fn locate_moov_walks_past_mdat() {
    let file = synthetic(avc1());
    let mut reads = 0;
    let header = locate_moov(file.len() as u64, &mut |offset, len| {
        reads += 1;
        let start = offset as usize;
        Ok(file[start..(start + len).min(file.len())].to_vec())
    })
    .unwrap();
    assert_eq!(&header.kind, b"moov");
    assert_eq!(header.offset, 20);
    assert_eq!(reads, 2, "ftyp header, then moov header");
}

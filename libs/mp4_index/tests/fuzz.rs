//! Fuzz target for the mp4 files a peer can share in chat: the whole file is the input.
//! Seeds are small files built here (a video file, a fragmented file, a sound moov with an edit list, a sample);
//! nothing is read from disk.
//!
//! - (a) `parse_file`: on `Ok`, `dts_100ns` never decreases along the samples (the doc lists them
//!   in decode order), `sync_sample_before` is inside the samples (any `pts`, `i64::MIN` and
//!   `i64::MAX` too), and `video_bytes` is the sum of the sizes. `parameter_sets_annex_b` follows.
//!   `duration_100ns` runs on every input, and on `Ok` it equals the index's duration.
//! - (b) `locate_moov` with a reader that serves slices of the input: on `Ok`, `parse_moov` of the
//!   cut-out payload (or the index from its fragments) agrees with `parse_file`.
//! - (c) The input as a `moov` payload: `parse_moov`, `tracks`, `audio_edit` and `aac_track`.
//!   As an `hvcC` record, its NALs must fit and indexing it in a movie must give the same result.
//! - (d) The input as a sample: `sample_to_annex_b` for each length size 0..=4 is an `Err` for any
//!   size but 1, 2 and 4; with size 4 and `Ok`, the output is no longer than the input (each
//!   4-byte length becomes a 4-byte start code).
//! - (e) The input after a fixed fragmented init: sample ranges fit, run times never go back,
//!   and stopping halfway through the input gives the same final index as one full read.

use makepad_fuzz::{fnv1a64, Target};
use makepad_mp4_index::{
    aac_track, audio_edit, duration_100ns, locate_moov, parameter_sets_annex_b, parse_file, parse_hvcc, parse_moov,
    sample_to_annex_b, tracks, Fragments, Mp4Error, VideoCodec,
};

use std::sync::OnceLock;

const MAX_LEN: usize = 4096;

fn run(bytes: &[u8]) {
    let whole = parse_file(bytes);
    let duration = duration_100ns(bytes);
    if let Ok(index) = &whole {
        assert_eq!(duration, Ok(index.duration_100ns), "duration agrees with the indexed video track");
        assert!(index.samples.windows(2).all(|w| w[0].dts_100ns <= w[1].dts_100ns), "decode timestamps never decrease along the samples");
        let hash = fnv1a64(bytes) as i64;
        for pts in [0, hash, hash >> 20, -hash, i64::MIN, i64::MAX] {
            let at = index.sync_sample_before(pts);
            assert!(index.samples.is_empty() && at == 0 || at < index.samples.len(), "sync_sample_before({pts}) is a sample of {}: {at}", index.samples.len());
        }
        assert_eq!(index.video_bytes(), index.samples.iter().map(|s| u64::from(s.size)).sum::<u64>(), "video_bytes is the sum of the sizes");
        let _ = parameter_sets_annex_b(&index.codec);
    }

    let mut read = |offset: u64, len: usize| -> Result<Vec<u8>, String> {
        let start = (offset as usize).min(bytes.len());
        Ok(bytes[start..start.saturating_add(len).min(bytes.len())].to_vec())
    };
    if let Ok(header) = locate_moov(bytes.len() as u64, &mut read) {
        // The header's fields are the file's own: a forged size must not overflow here.
        let start = header.offset.saturating_add(header.header_len);
        let end = header.size.map_or(bytes.len() as u64, |size| header.offset.saturating_add(size));
        if start <= end && end <= bytes.len() as u64 {
            let moov = &bytes[start as usize..end as usize];
            let located = match parse_moov(moov) {
                Err(Mp4Error::Fragmented) => Fragments::new(moov, end).and_then(|mut fragments| {
                    fragments.extend(bytes.len() as u64, &mut read)?;
                    fragments.video_index()
                }),
                index => index,
            };
            assert_eq!(located, whole, "the located index agrees with the whole-file parser");
            let _ = aac_track(moov);
        }
    }

    check_fragments(bytes);

    let _ = parse_moov(bytes);
    let _ = tracks(bytes);
    let _ = audio_edit(bytes);
    let _ = aac_track(bytes);

    // The adjacent free box must never supply a missing length or NAL.
    let trak = sample_trak(b"vide", hevc_entry(b"hev1", bytes));
    let indexed = parse_moov(&trak).map(|index| index.codec);
    assert_eq!(indexed, parse_hvcc(bytes), "indexing reads exactly the hvcC payload");
    if let Ok(codec @ VideoCodec::Hevc { vps, sps, pps, sei, .. }) = &indexed {
        let mut nal_bytes = 0;
        let mut count = 0;
        for nal in vps.iter().chain(sps).chain(pps).chain(sei) {
            assert!(nal.is_empty() || bytes.windows(nal.len()).any(|w| w == nal), "NAL belongs to hvcC");
            nal_bytes += nal.len();
            count += 1;
        }
        assert!(nal_bytes + 2 * count <= bytes.len() - 23, "NALs and their lengths fit in hvcC");
        assert_eq!(parameter_sets_annex_b(codec).len(), nal_bytes + 4 * count);
    }

    for n in 0..=4u8 {
        let mut out = Vec::new();
        let result = sample_to_annex_b(bytes, n, &mut out);
        assert!(matches!(n, 1 | 2 | 4) || result.is_err(), "a NAL length size of {n} is refused");
        if n == 4 && result.is_ok() {
            assert!(out.len() <= bytes.len(), "each 4-byte length becomes a 4-byte start code: {} bytes from {}", out.len(), bytes.len());
        }
    }
}

fn check_fragments(input: &[u8]) {
    static INIT: OnceLock<Vec<u8>> = OnceLock::new();
    let moov = INIT.get_or_init(fragment_moov);
    let first = moov.len() as u64 + 8;
    let initial = || Fragments::new(moov, first).unwrap();
    let extend = |index: &mut Fragments, len: usize| {
        index.extend(first + len as u64, &mut |offset, count| {
            let start = usize::try_from(offset.checked_sub(first).unwrap()).unwrap();
            let end = start.checked_add(count).unwrap();
            assert!(end <= len, "read crossed the supplied byte limit");
            Ok(input[start..end].to_vec())
        })
    };

    let mut whole = initial();
    if extend(&mut whole, input.len()).is_err() { return; }
    let limit = first + input.len() as u64;
    for track in &whole.tracks {
        let mut end_time = 0u64;
        for run in &track.runs {
            assert!(end_time <= run.time, "per-track runs cover nonoverlapping decode times");
            let mut end = run.offset;
            end_time = run.time;
            if let Some(listed) = run.listed {
                for sample in &track.samples[listed..listed.checked_add(run.count as usize).unwrap()] {
                    end = end.checked_add(u64::from(sample.size)).unwrap();
                    end_time = end_time.checked_add(u64::from(sample.duration)).unwrap();
                    assert!(end <= limit, "listed sample fits in the file");
                }
            } else {
                end = end.checked_add(u64::from(run.count) * u64::from(run.size)).unwrap();
                end_time = end_time.checked_add(u64::from(run.count) * u64::from(run.duration)).unwrap();
            }
            assert!(end <= limit, "every contiguous sample range fits in the file");
        }
        assert!(end_time <= track.end_time);
    }
    let mut split = initial();
    extend(&mut split, input.len() / 2).unwrap();
    extend(&mut split, input.len()).unwrap();
    assert_eq!(split, whole, "incremental and one-pass indexes agree");
}

// ---------------------------------------------------------------------------------------------
// Seeds: the in-crate tests' builders.

fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn full(kind: &[u8; 4], version: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![version, 0, 0, 0];
    p.extend_from_slice(payload);
    bx(kind, &p)
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn avc1() -> Vec<u8> {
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

/// The moov payload of one video track of three samples in two chunks, with a B-frame (ctts).
fn sample_trak(handler: &[u8; 4], entry: Vec<u8>) -> Vec<u8> {
    let stts = full(b"stts", 0, &u32s(&[1, 3, 3000]));
    let ctts = full(b"ctts", 0, &u32s(&[3, 1, 3000, 1, 9000, 1, 3000]));
    let stss = full(b"stss", 0, &u32s(&[1, 1]));
    let stsc = full(b"stsc", 0, &u32s(&[2, 1, 2, 1, 2, 1, 1]));
    let stsz = full(b"stsz", 0, &u32s(&[0, 3, 100, 50, 70]));
    let stco = full(b"stco", 0, &u32s(&[2, 1000, 5000]));
    trak_with_tables(handler, entry, 9000, &[stts, ctts, stss, stsc, stsz, stco].concat())
}

fn trak_with_tables(handler: &[u8; 4], entry: Vec<u8>, duration: u32, tables: &[u8]) -> Vec<u8> {
    let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], handler, &[0u8; 12], b"\0"].concat());
    let mut mdhd = u32s(&[0, 0, 90000, duration]);
    mdhd.extend_from_slice(&[0, 0, 0, 0]);
    let mdhd = full(b"mdhd", 0, &mdhd);
    let mut tkhd = vec![0u8; 20 + 8 + 2 + 2 + 2 + 2 + 36];
    tkhd[8..12].copy_from_slice(&1u32.to_be_bytes());
    tkhd.extend_from_slice(&(640u32 << 16).to_be_bytes());
    tkhd.extend_from_slice(&(360u32 << 16).to_be_bytes());
    let tkhd = full(b"tkhd", 0, &tkhd);
    let stsd = full(b"stsd", 0, &[u32s(&[1]), entry].concat());
    let stbl = bx(b"stbl", &[stsd.as_slice(), tables].concat());
    let mdia = bx(b"mdia", &[mdhd, hdlr, bx(b"minf", &stbl)].concat());
    bx(b"trak", &[tkhd, mdia].concat())
}

fn video_moov() -> Vec<u8> {
    sample_trak(b"vide", avc1())
}

fn fragment_moov() -> Vec<u8> {
    let tables = [
        full(b"stts", 0, &u32s(&[0])), full(b"stsc", 0, &u32s(&[0])),
        full(b"stsz", 0, &u32s(&[0, 0])), full(b"stco", 0, &u32s(&[0])),
    ].concat();
    let trak = trak_with_tables(b"vide", avc1(), 0, &tables);
    [mvhd(), trak, bx(b"mvex", &full(b"trex", 0, &u32s(&[1, 1, 3000, 4, 0])))].concat()
}

fn fragment_tail() -> Vec<u8> {
    let moof = |offset| {
        let tfhd = bx(b"tfhd", &u32s(&[0x020000, 1]));
        // Listed pictures with signed composition offsets, then a contiguous uniform run.
        let listed = bx(b"trun", &u32s(&[0x01000e01, 2, offset, 3, 0, 100, 5, 0x10000, (-200i32) as u32]));
        let uniform = full(b"trun", 0, &u32s(&[2]));
        bx(b"moof", &[full(b"mfhd", 0, &u32s(&[1])), bx(b"traf", &[tfhd, listed, uniform].concat())].concat())
    };
    [moof(moof(0).len() as u32 + 8), bx(b"mdat", &[0; 16])].concat()
}

fn hevc_entry(kind: &[u8; 4], config: &[u8]) -> Vec<u8> {
    bx(kind, &[vec![0; 78], bx(b"hvcC", config), bx(b"free", &[0; 8])].concat())
}

fn mp4a() -> Vec<u8> {
    let mut decoder = vec![0; 13];
    decoder[..2].copy_from_slice(&[0x40, 0x15]);
    decoder.extend_from_slice(&[5, 2, 0x11, 0x90]); // AudioSpecificConfig, 48 kHz stereo LC
    let mut es = vec![0, 1, 0, 4, decoder.len() as u8];
    es.extend(decoder);
    es.extend_from_slice(&[6, 1, 2]);
    let descriptors = [vec![3, 0x80, 0x80, 0x80, es.len() as u8], es].concat();
    let mut entry = vec![0; 28];
    entry[16..18].copy_from_slice(&2u16.to_be_bytes());
    entry[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
    entry.extend(full(b"esds", 0, &descriptors));
    bx(b"mp4a", &entry)
}

fn sound_trak(edits: &[(u32, i32)]) -> Vec<u8> {
    let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], b"soun", &[0u8; 12], b"\0"].concat());
    let mut mdhd = u32s(&[0, 0, 44_100, 441_000]);
    mdhd.extend_from_slice(&[0, 0, 0, 0]);
    let mdia = bx(b"mdia", &[full(b"mdhd", 0, &mdhd), hdlr].concat());
    let mut trak = Vec::new();
    let mut body = u32s(&[edits.len() as u32]);
    for (duration, time) in edits {
        body.extend_from_slice(&duration.to_be_bytes());
        body.extend_from_slice(&time.to_be_bytes());
        body.extend_from_slice(&[0, 1, 0, 0]);
    }
    trak.extend(bx(b"edts", &full(b"elst", 0, &body)));
    trak.extend(mdia);
    bx(b"trak", &trak)
}

fn mvhd() -> Vec<u8> {
    let mut mvhd = u32s(&[0, 0, 1000, 10_000]);
    mvhd.extend_from_slice(&[0u8; 80]);
    full(b"mvhd", 0, &mvhd)
}

fn seeds(out: &mut Vec<Vec<u8>>) {
    let moov = [mvhd(), sound_trak(&[(500, -1), (3000, 2112)]), video_moov()].concat();
    let file = [bx(b"ftyp", b"isom\0\0\0\0isom"), bx(b"moov", &[video_moov()].concat()), bx(b"mdat", &[0u8; 16])].concat();
    out.push(file);
    let tail = fragment_tail();
    out.push([bx(b"moov", &fragment_moov()), tail.clone()].concat());
    out.push(tail); // target (e) supplies the init
    out.push([bx(b"ftyp", b"isom\0\0\0\0isom"), bx(b"moov", &moov), bx(b"mdat", &[0u8; 16])].concat());
    out.push(moov);
    out.push(video_moov());
    let mut config = vec![0; 23];
    config[21] = 3;
    out.push(bx(b"moov", &sample_trak(b"vide", hevc_entry(b"hev1", &config))));
    config[22] = 5;
    for kind in [32, 33, 34, 39, 40] {
        config.extend_from_slice(&[kind, 0, 1, 0, 2, kind << 1, 1]);
    }
    out.push(bx(b"moov", &sample_trak(b"vide", hevc_entry(b"hvc1", &config))));
    out.push(config);
    let audio = [mvhd(), sample_trak(b"soun", mp4a())].concat();
    out.push(bx(b"moov", &audio));
    out.push(audio);
    // Samples of 4-byte NAL lengths: an SPS and an IDR.
    out.push([&5u32.to_be_bytes()[..], &[0x67, 0x64, 0, 0x1e, 0xac], &3u32.to_be_bytes(), &[0x65, 0x88, 0x84]].concat());
    // A moof where a moov would be, and a box that claims the rest of the file.
    out.push([bx(b"ftyp", b"isom"), bx(b"moof", &[0u8; 8])].concat());
    out.push([bx(b"ftyp", b"isom"), vec![0, 0, 0, 0], b"moov".to_vec(), video_moov()].concat());
}

const DICT: &[&[u8]] = &[
    b"ftyp", b"moov", b"mvhd", b"trak", b"tkhd", b"mdia", b"mdhd", b"hdlr", b"vide", b"soun", b"minf", b"stbl", b"stsd", b"stts",
    b"ctts", b"stss", b"stsc", b"stsz", b"stco", b"co64", b"edts", b"elst", b"avc1", b"avcC", b"hvc1", b"hev1", b"hvcC",
    b"mp4a", b"esds", b"mvex", b"trex", b"moof", b"traf", b"tfhd", b"tfdt", b"trun", b"mdat",
    &[0, 0, 0, 1], &[0xff, 0xff, 0xff, 0xff], &[0, 0, 0, 0], &[0, 0, 0, 0, 0, 0, 0, 1],
];

static MP4_INDEX: Target = Target { name: "mp4_index", run, seeds, dict: DICT, max_len: MAX_LEN, smoke_execs: MP4_INDEX_EXECS, ..Target::BASE };
const MP4_INDEX_REGRESS: &[(&str, &[u8])] = &[
    ("a child box whose 64-bit size wraps pos + size back inside its container (the bounds check passed, the slice panicked)",
     b"\x00\x00\x00\x08free\x00\x00\x00\x01free\xff\xff\xff\xff\xff\xff\xff\xfc"),
];
/// A run parses the input as a file and as a moov, and a forged sample count can be large: the
/// default count, to be checked against the time budget.
const MP4_INDEX_EXECS: u32 = 1000;

#[test]
fn fuzz_mp4_index() {
    makepad_fuzz::run(&MP4_INDEX, MP4_INDEX_REGRESS)
}

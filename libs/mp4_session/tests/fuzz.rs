//! Pure demux target. Seeds include video and AAC tracks in the same mdat.
use makepad_fuzz::{fnv1a64, Target};
use makepad_mp4_index::{locate_moov, Mp4Error};
use makepad_mp4_write::{FragmentWriter, TrackKind, TrackSpec};
use makepad_mp4_session::{Demux, Mp4SessionError, PacketKind};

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

/// Three samples in decode order. The first two are sync samples.
fn sample_trak(handler: &[u8; 4], entry: Vec<u8>, base: u32, stts: &[u32], ctts: &[u32]) -> Vec<u8> {
    let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], handler, &[0u8; 12], b"\0"].concat());
    let mut mdhd = u32s(&[0, 0, 90000, 9000]);
    mdhd.extend_from_slice(&[0, 0, 0, 0]);
    let mdhd = full(b"mdhd", 0, &mdhd);
    let mut tkhd = vec![0u8; 20 + 8 + 2 + 2 + 2 + 2 + 36];
    tkhd.extend_from_slice(&(640u32 << 16).to_be_bytes());
    tkhd.extend_from_slice(&(360u32 << 16).to_be_bytes());
    let tkhd = full(b"tkhd", 0, &tkhd);
    let stsd = full(b"stsd", 0, &[u32s(&[1]), entry].concat());
    let stts = full(b"stts", 0, &u32s(stts));
    let ctts = full(b"ctts", 0, &u32s(ctts));
    let stss = full(b"stss", 0, &u32s(&[2, 1, 2]));
    let stsc = full(b"stsc", 0, &u32s(&[2, 1, 2, 1, 2, 1, 1]));
    let stsz = full(b"stsz", 0, &u32s(&[0, 3, 100, 50, 70]));
    let stco = full(b"stco", 0, &u32s(&[2, base, base + 150]));
    let stbl = bx(b"stbl", &[stsd, stts, ctts, stss, stsc, stsz, stco].concat());
    let mdia = bx(b"mdia", &[mdhd, hdlr, bx(b"minf", &stbl)].concat());
    bx(b"trak", &[tkhd, mdia].concat())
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

fn mvhd() -> Vec<u8> {
    let mut mvhd = u32s(&[0, 0, 1000, 10_000]);
    mvhd.extend_from_slice(&[0u8; 80]);
    full(b"mvhd", 0, &mvhd)
}

fn movie() -> Vec<u8> {
    let mdat = bx(b"mdat", &[0; 440]);
    let stts = &[1, 3, 3000];
    let ctts = &[3, 1, 3000, 1, 9000, 1, 3000];
    let tracks = [mvhd(), sample_trak(b"vide", avc1(), 8, stts, ctts),
        sample_trak(b"soun", mp4a(), 228, stts, ctts)].concat();
    [mdat, bx(b"moov", &tracks)].concat()
}

fn moov_extent(file: &[u8]) -> Option<std::ops::Range<usize>> {
    let header = locate_moov(file.len() as u64, &mut |pos, len| {
        let tail = file.get(pos as usize..).unwrap_or_default();
        Ok(tail[..len.min(tail.len())].to_vec())
    }).ok()?;
    let at = usize::try_from(header.offset).ok()?;
    let start = at.checked_add(header.header_len as usize)?;
    let end = match header.size {
        Some(size) => at.checked_add(usize::try_from(size).ok()?)?,
        None => file.len(),
    };
    file.get(start..end).map(|_| start..end)
}

fn moov(file: &[u8]) -> Option<&[u8]> { file.get(moov_extent(file)?) }

#[test]
fn demux_orders_and_seeks() {
    use PacketKind::{Audio, Video};
    let file = movie();
    let payload = moov(&file).unwrap();
    let mut demux = Demux::new(payload, file.len() as u64).unwrap();
    let mut packets: Vec<_> = demux.by_ref().take(2).collect();
    let saved = demux.position();
    let rest: Vec<_> = demux.by_ref().collect();
    demux.restore(saved);
    assert_eq!(demux.by_ref().collect::<Vec<_>>(), rest, "restore repeats the packets from a saved place");
    packets.extend(rest);
    assert_eq!(packets.iter().map(|p| (p.kind, p.range.clone())).collect::<Vec<_>>(),
        [(Video, 8..108), (Audio, 228..328), (Video, 108..158),
         (Audio, 328..378), (Video, 158..228), (Audio, 378..448)]);
    assert!(packets[2].pts_100ns > packets[4].pts_100ns, "reordered pictures come in decode order");
    let second_key = packets[2].pts_100ns;
    demux.seek(second_key - 1);
    assert_eq!(demux.next(), Some(packets[0].clone()));
    demux.seek(second_key);
    assert_eq!(demux.next(), Some(packets[2].clone()));
    assert!(matches!(Demux::new(&bx(b"mvex", &[]), 8), Err(Mp4SessionError::Index(Mp4Error::Fragmented))));
    assert!(matches!(Demux::new(payload, 227), Err(Mp4SessionError::Index(_))), "truncated video sample");
    let video_only = Demux::new(payload, 228).unwrap();
    assert!(video_only.into_iter().all(|p| p.kind == Video), "bad audio extent preserves video");

    let track = sample_trak(b"vide", avc1(), 8, &[2, 1, 0, 2, 3000], &[1, 3, 0]);
    let mut demux = Demux::new(&[mvhd(), track].concat(), 228).expect("two sync samples at time zero");
    let start = demux.position();
    let all: Vec<_> = demux.by_ref().collect();
    assert_eq!(all[0].range, 8..108, "the fresh decoder starts at sample 0");
    demux.restore(start);
    assert_eq!(demux.by_ref().collect::<Vec<_>>(), all, "a restart begins at the decoder's first unit");
    demux.seek(0);
    assert_eq!(demux.next().as_ref(), Some(&all[1]), "on this table a time does not name the start");
}

fn walk(bytes: &[u8]) {
    let length = bytes.len() as u64;
    let pts = fnv1a64(bytes) as i64;
    for payload in [Some(bytes), moov(bytes)].into_iter().flatten() {
        if let Ok(mut demux) = Demux::new(payload, length) {
            for target in [0, pts, i64::MAX, i64::MIN] {
                demux.seek(target);
                let saved = demux.position();
                let packets: Vec<_> = demux.by_ref().collect();
                for p in &packets {
                    assert!(p.range.start <= p.range.end && p.range.end <= length);
                }
                demux.restore(saved);
                assert!(demux.by_ref().eq(packets), "restore repeats the packets from a saved place");
            }
        }
    }
}

fn seeds(out: &mut Vec<Vec<u8>>) { out.push(movie()); }

#[test]
fn mp4_session_demux() {
    const TARGET: Target = Target {
        name: "mp4_session_demux", run: walk, seeds, max_len: 4096, smoke_execs: 1000,
        dict: &[b"moov", b"trak", b"stsz", b"stco", b"stss", b"mvex", b"ctts", b"soun", b"vide"],
        ..Target::BASE
    };
    const REGRESS: &[(&str, &[u8])] = &[];
    makepad_fuzz::run(&TARGET, REGRESS);
}

fn fragment_index(file: &[u8], moov: &[u8], first: usize) -> Result<Demux, Mp4SessionError> {
    Demux::fragmented(moov, first as u64, file.len() as u64, &mut |pos, count| {
        let at = usize::try_from(pos).unwrap();
        // The index must only request bytes inside the file.
        Ok(file[at..at + count].to_vec())
    })
}

fn walk_fragments(file: &[u8]) {
    let split = file.len() / 2;
    for extent in [Some(0..split), moov_extent(file)].into_iter().flatten() {
        if let Ok(mut demux) = fragment_index(file, &file[extent.clone()], extent.end) {
            for pts in [0, fnv1a64(file) as i64, i64::MAX] {
                demux.seek(pts);
                let saved = demux.position();
                // A PCM tfdt can name hours of silence without a single byte of media.
                // Bound the fuzz walk by input size; playback emits the whole gap lazily.
                for packet in demux.by_ref().take(file.len() + 1) {
                    assert!(packet.range.start <= packet.range.end && packet.range.end <= file.len() as u64);
                    assert!(packet.pcm_frames as usize <= makepad_mp4_session::SOUND_CHUNK_FRAMES);
                }
                demux.restore(saved);
            }
        }
    }
}

// A short all-keyframe recording keeps the whole moof and mdat within reach of
// the mutator. Compare the payload bytes, since re-muxing relocates every range.
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn recorded_fragment_seed() -> Vec<u8> {
    use makepad_mp4_index::{aac_track, tracks};
    use makepad_video::{PcmAudioTrackOptions, VideoFileCodec, VideoFileEncoder, VideoFileEncoderOptions};
    let path = std::env::temp_dir().join(format!("makepad-fragment-seed-{}.mp4", std::process::id()));
    let mut encoder = VideoFileEncoder::new(path.to_str().unwrap(), VideoFileEncoderOptions {
        codec: VideoFileCodec::H264, width: 96, height: 64, fps_num: 25, fps_den: 1, keyframe_only: true,
        audio: Some(PcmAudioTrackOptions { channels: 2, sample_rate: 48_000, aac_bitrate_bps: 128_000 }),
        ..Default::default()
    }).unwrap();
    for y in [64, 96, 128] {
        encoder.push_frame_nv12(&vec![y; 96 * 64 * 3 / 2], None).unwrap();
    }
    encoder.push_audio_i16(&vec![0; 3 * 1920 * 2]).unwrap();
    encoder.finish().unwrap();
    let flat = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let payload = moov(&flat).unwrap();
    let tracks = tracks(payload).unwrap();
    let video = tracks.iter().find(|t| &t.handler == b"vide").unwrap();
    let aac = aac_track(payload).unwrap().unwrap();
    let edit = makepad_mp4_index::audio_edit(payload).unwrap();
    let priming = edit.map_or(0, |e| e.in_samples(aac.sample_rate).0);
    let config = video.stsd.windows(4).position(|s| s == b"avcC").unwrap();
    let len = u32::from_be_bytes(video.stsd[config-4..config].try_into().unwrap()) as usize;
    let avcc = video.stsd[config+4..config-4+len].to_vec();
    let mut writer = FragmentWriter::new(vec![
        TrackSpec { kind: TrackKind::Avc { width: 96, height: 64, avcc }, timescale: video.timescale, enabled: true, alternate_group: 0 },
        TrackSpec { kind: TrackKind::Aac { channels: 2, config: aac.config, bitrate_bps: 128_000, priming: priming as u32 },
            timescale: aac.timescale, enabled: true, alternate_group: 0 },
    ]).unwrap();
    let mut fragmented = Vec::new();
    writer.init(&mut fragmented);
    let mut ends = [0u64; 2];
    for (track, entries) in [&video.samples, &aac.samples].into_iter().enumerate() {
        for sample in entries {
            let at = sample.offset as usize;
            writer.push(track, &flat[at..at + sample.size as usize], ends[track]).unwrap();
            ends[track] += u64::from(sample.duration);
        }
    }
    writer.finish_fragment(fragmented.len() as u64, &ends, &mut fragmented).unwrap();
    let extent = moov_extent(&fragmented).unwrap();
    let packets = |index: Demux, file: &[u8]| index.map(|p| {
        let bytes = file[p.range.start as usize..p.range.end as usize].to_vec();
        (p.kind, p.pts_100ns, p.sync, bytes)
    }).collect::<Vec<_>>();
    let indexed = fragment_index(&fragmented, &fragmented[extent.clone()], extent.end).unwrap();
    assert_eq!(packets(Demux::new(payload, flat.len() as u64).unwrap(), &flat),
        packets(indexed, &fragmented), "re-mux keeps every packet, timestamp, sync flag and byte in order");
    fragmented
}

fn fragment_seeds(out: &mut Vec<Vec<u8>>) {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    out.push(recorded_fragment_seed());
    let entry = avc1();
    let mut writer = FragmentWriter::new(vec![
        TrackSpec { kind: TrackKind::Avc { width: 640, height: 360, avcc: entry[94..].to_vec() },
            timescale: 10_000_000, enabled: true, alternate_group: 0 },
        TrackSpec { kind: TrackKind::Pcm { channels: 2, bits: 16 }, timescale: 48_000, enabled: true, alternate_group: 0 }
    ]).unwrap();
    let mut file = Vec::new();
    writer.init(&mut file);
    for n in 0..2 {
        writer.push(0, &[1, 2, 3], n * 400_000).unwrap();
        writer.push_uniform(1, &[1, 2, 3, 4], 1).unwrap();
        writer.finish_fragment(file.len() as u64, &[(n + 1) * 400_000, (n + 1) * 1920], &mut file).unwrap();
    }
    out.push(file);
}

#[test]
fn fragmented_demux() {
    const TARGET: Target = Target {
        name: "fragmented_demux", run: walk_fragments, seeds: fragment_seeds, max_len: 4096, smoke_execs: 1000,
        dict: &[b"moov", b"moof", b"mvex", b"traf", b"tfhd", b"tfdt", b"trun", b"mdat", b"mp4a", b"ipcm", b"pcmC"],
        ..Target::BASE
    };
    makepad_fuzz::run(&TARGET, &[]);
}

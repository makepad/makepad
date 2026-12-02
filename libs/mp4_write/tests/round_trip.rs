use makepad_mp4_index::{audio_edit, Fragments};
use makepad_mp4_write::{random_access, FragmentWriter, TrackKind, TrackSpec, WriteError};

const ASC: [u8; 2] = [0x11, 0x90]; // AAC-LC, 48 kHz, stereo
const AVCC: &[u8] = &[
    1, 0x64, 0, 0x1e, 0xff, 0xe1, 0, 9, 0x67, 0x64, 0, 0x1e, 0xac, 0xd9, 0x40, 0xa0, 0x5f,
    1, 0, 4, 0x68, 0xeb, 0xe3, 0xcb,
];

fn video() -> TrackSpec {
    TrackSpec {
        kind: TrackKind::Avc { width: 640, height: 360, avcc: AVCC.to_vec() },
        timescale: 10_000_000, enabled: true, alternate_group: 0,
    }
}

fn pcm() -> TrackSpec {
    TrackSpec {
        kind: TrackKind::Pcm { channels: 2, bits: 16 },
        timescale: 48_000, enabled: false, alternate_group: 1,
    }
}

fn aac() -> TrackSpec {
    TrackSpec {
        kind: TrackKind::Aac { channels: 2, config: ASC.to_vec(), bitrate_bps: 192_000, priming: 2112 },
        timescale: 48_000, enabled: true, alternate_group: 1,
    }
}

// The small test files have only 32-bit box headers.
fn boxes(mut bytes: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let size = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        let (whole, rest) = bytes.split_at(size);
        let kind = whole[4..8].try_into().unwrap();
        bytes = rest;
        Some((kind, &whole[8..]))
    })
}

fn child<'a>(bytes: &'a [u8], name: &[u8; 4]) -> &'a [u8] {
    boxes(bytes).find(|(kind, _)| kind == name).unwrap().1
}

fn index(file: &[u8], first: usize) -> Fragments {
    let mut index = Fragments::new(child(&file[..first], b"moov"), first as u64).unwrap();
    index.extend(file.len() as u64, &mut |pos, n| {
        Ok(file[pos as usize..pos as usize + n].to_vec())
    }).unwrap();
    assert_eq!(index.end(), file.len() as u64);
    index
}

fn descriptor(bytes: &[u8], tag: u8) -> &[u8] {
    assert_eq!(bytes[0], tag);
    let mut size = 0;
    for i in 1..=4 {
        size = (size << 7) | usize::from(bytes[i] & 0x7f);
        if bytes[i] & 0x80 == 0 {
            return &bytes[i + 1..i + 1 + size];
        }
    }
    panic!("unterminated descriptor size")
}

#[test]
fn a_written_file_reads_back_sample_for_sample() {
    let mut writer = FragmentWriter::new(vec![video(), aac(), pcm()]).unwrap();
    let mut file = Vec::new();
    writer.init(&mut file);
    let first = file.len();
    let mut pictures = Vec::new();
    let mut packets = Vec::new();
    let mut sound = Vec::new();
    for fragment in 0..3 {
        let mut payload_bytes = 0;
        for i in 0..4 {
            let time = fragment * 1_000_000 + i * 333_333;
            let mut nal = vec![32u8; 36];
            nal[..4].copy_from_slice(&32u32.to_be_bytes());
            nal[4] = 0x65;
            nal[5..].fill((fragment * 4 + i) as u8);
            writer.push(0, &nal, time).unwrap();
            payload_bytes += nal.len();
            pictures.push((time, nal));
        }
        for i in 0..5 {
            let number = fragment * 5 + i;
            let packet = vec![number as u8; 8 + i as usize];
            writer.push(1, &packet, number * 1024).unwrap();
            payload_bytes += packet.len();
            packets.push(packet);
        }
        let start = sound.len();
        for frame in fragment * 4800..(fragment + 1) * 4800 {
            let left = frame as i16;
            sound.extend_from_slice(&left.to_le_bytes());
            sound.extend_from_slice(&(!left).to_le_bytes());
        }
        // Two pushes are one uniform run, with no per-frame sample table.
        for half in sound[start..].chunks_exact(2400 * 4) {
            writer.push_uniform(2, half, 2400).unwrap();
        }
        assert_eq!(writer.open_bytes(), payload_bytes + 4800 * 4);
        assert_eq!(writer.open_samples(2), 4800);
        let end = fragment + 1;
        writer.finish_fragment(file.len() as u64, &[end * 1_000_000, end * 5120, end * 4800], &mut file).unwrap();
        assert_eq!(writer.open_bytes(), 0);
    }
    let index = index(&file, first);
    assert_eq!(index.moofs.len(), 3);
    assert_eq!(index.tracks.len(), 3);
    let (video, aac, pcm) = (&index.tracks[0], &index.tracks[1], &index.tracks[2]);
    assert!(video.enabled && aac.enabled && !pcm.enabled);
    assert_eq!((video.timescale, aac.timescale, pcm.timescale), (10_000_000, 48_000, 48_000));
    assert_eq!((video.width, video.height), (640, 360));
    let entry = child(&child(&video.stsd, b"stsd")[8..], b"avc1");
    assert_eq!(child(&entry[78..], b"avcC"), AVCC);

    assert_eq!(video.samples.len(), 12);
    assert_eq!(video.samples.iter().map(|s| s.duration).sum::<u32>(), 3_000_000);
    for (i, (time, nal)) in pictures.iter().enumerate() {
        let sample = video.sample_at(*time).unwrap();
        let next = pictures.get(i + 1).map_or(3_000_000, |(time, _)| *time);
        assert_eq!((sample.time, u64::from(sample.duration), sample.sync), (*time, next - time, true));
        let offset = sample.offset as usize;
        assert_eq!(&file[offset..offset + sample.size as usize], nal.as_slice());
    }

    assert_eq!(aac.samples.len(), 15);
    for (i, packet) in packets.iter().enumerate() {
        let time = i as u64 * 1024;
        let sample = aac.sample_at(time).unwrap();
        assert_eq!((sample.time, sample.duration), (time, 1024));
        let offset = sample.offset as usize;
        assert_eq!(&file[offset..offset + sample.size as usize], packet.as_slice());
    }
    let stsd = child(&aac.stsd, b"stsd");
    let entry = child(&stsd[8..], b"mp4a");
    let esds = child(&entry[28..], b"esds");
    let es = descriptor(&esds[4..], 3);
    let decoder = descriptor(&es[3..], 4);
    assert_eq!(&decoder[5..9], &192_000u32.to_be_bytes());
    assert_eq!(&decoder[9..13], &192_000u32.to_be_bytes());
    assert_eq!(descriptor(&decoder[13..], 5), ASC);
    let edit = audio_edit(child(&file[..first], b"moov")).unwrap().unwrap();
    assert_eq!((edit.media_time, edit.segment_duration), (2112, 0));

    assert_eq!(pcm.end_time, 14_400);
    assert!(pcm.samples.is_empty());
    assert_eq!(pcm.runs.len(), 3);
    for (i, expected) in sound.chunks_exact(4800 * 4).enumerate() {
        let (at, left, size, sync) = pcm.uniform_at(i as u64 * 4800).unwrap();
        assert_eq!((left, size, sync), (4800, 4, true));
        assert_eq!(&file[at as usize..at as usize + expected.len()], expected);
    }
    let entry = child(&child(&pcm.stsd, b"stsd")[8..], b"ipcm");
    assert_eq!(child(&entry[28..], b"pcmC"), [0, 0, 0, 0, 1, 16]);
    assert_eq!(child(&entry[28..], b"chnl"), [0, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn an_aac_track_carries_its_roll_group() {
    fn group_after(parent: &[u8], previous: [u8; 4], group: [u8; 4]) -> &[u8] {
        assert_eq!(boxes(parent).filter(|(kind, _)| *kind == group).count(), 1, "one roll box per parent");
        let mut children = boxes(parent);
        children.find(|(kind, _)| *kind == previous).unwrap();
        let (kind, payload) = children.next().unwrap();
        assert_eq!(kind, group, "roll box follows its sample table");
        payload
    }

    let mut writer = FragmentWriter::new(vec![aac()]).unwrap();
    let mut file = Vec::new();
    writer.init(&mut file);
    let first = file.len();
    let mut stbl = file.as_slice();
    for kind in [b"moov", b"trak", b"mdia", b"minf", b"stbl"] {
        stbl = child(stbl, kind);
    }
    let sgpd = group_after(stbl, *b"stsd", *b"sgpd");
    assert_eq!(sgpd, b"\x01\0\0\0roll\0\0\0\x02\0\0\0\x01\xff\xff",
        "version 1, one two-byte roll description with distance -1");

    let mut time = 0;
    for count in [4u32, 5, 6] {
        for _ in 0..count {
            writer.push(0, &[1], time).unwrap();
            time += 1024;
        }
        let start = file.len();
        writer.finish_fragment(start as u64, &[time], &mut file).unwrap();
        let traf = child(child(&file[start..], b"moof"), b"traf");
        let trun = child(traf, b"trun");
        let sbgp = group_after(traf, *b"trun", *b"sbgp");
        assert_eq!(&sbgp[..12], b"\0\0\0\0roll\0\0\0\x01", "version 0, one roll entry");
        assert_eq!(&trun[4..8], &count.to_be_bytes());
        assert_eq!(&sbgp[12..16], &trun[4..8], "roll group covers this fragment's samples");
        assert_eq!(&sbgp[16..], &1u32.to_be_bytes(), "first description in sgpd");
    }
    let index = index(&file, first);
    assert_eq!(index.tracks[0].samples.len(), 15, "all AAC samples index with their roll groups");
}

#[test]
fn the_last_sample_can_be_short() {
    let mut writer = FragmentWriter::new(vec![aac()]).unwrap();
    let mut file = Vec::new();
    writer.init(&mut file);
    let first = file.len();
    for time in [0, 1024, 2048] {
        writer.push(0, &[1], time).unwrap();
    }
    writer.finish_fragment(first as u64, &[2432], &mut file).unwrap();
    let index = index(&file, first);
    let track = &index.tracks[0];
    assert_eq!(track.samples[2].duration, 384, "only the tail of the final packet is cut");
    assert_eq!(track.end_time, 2432, "the track ends at the requested frame");
}

#[test]
fn the_writer_refuses_time_going_back() {
    let start = || {
        let mut w = FragmentWriter::new(vec![video()]).unwrap();
        w.push(0, &[1], 0).unwrap();
        w.finish_fragment(1024, &[10], &mut Vec::new()).unwrap();
        w
    };
    let mut writer = start();
    let mut clean = start();
    assert_eq!(writer.push(0, &[2], 9), Err(WriteError::TimeWentBack { track: 0 }));
    writer.push(0, &[3], 10).unwrap();
    assert_eq!(writer.push(0, &[4], 10), Err(WriteError::TimeWentBack { track: 0 }));
    writer.push(0, &[5], 20).unwrap();
    assert_eq!(writer.push_uniform(0, &[2], 1), Err(WriteError::NotUniform));
    let mut out = vec![7, 8, 9];
    let mut expected = out.clone();
    assert_eq!(writer.finish_fragment(2048, &[20], &mut out), Err(WriteError::TimeWentBack { track: 0 }));
    assert_eq!(out, expected, "a failed finish preserves earlier output");
    assert_eq!(writer.open_samples(0), 2);
    writer.discard_fragment();
    assert_eq!(writer.open_bytes(), 0);
    writer.push(0, &[6], 10).unwrap();
    clean.push(0, &[6], 10).unwrap();
    assert_eq!(writer.finish_fragment(u64::MAX, &[15], &mut out), Err(WriteError::TooLarge));
    writer.finish_fragment(2048, &[15], &mut out).unwrap();
    clean.finish_fragment(2048, &[15], &mut expected).unwrap();
    writer.random_access(u64::MAX, &mut out);
    clean.random_access(u64::MAX, &mut expected);
    assert_eq!(out, expected, "clocks, sequence, payload and random access survive discard and retry");
}

#[test]
fn random_access_names_the_fragments_below_the_limit() {
    let mut writer = FragmentWriter::new(vec![video()]).unwrap();
    let mut offsets = Vec::new();
    let mut entries = Vec::new();
    let mut file = Vec::new();
    for i in 0..3 {
        let time = (1u64 << 33) + i * 120;
        let at = (1u64 << 34) + file.len() as u64;
        offsets.push(at);
        entries.push((time, at));
        writer.push(0, &[i as u8], time).unwrap();
        let start = file.len();
        writer.finish_fragment(at, &[time + 120], &mut file).unwrap();
        let mfhd = child(child(&file[start..], b"moof"), b"mfhd");
        assert_eq!(&mfhd[4..], &(i as u32 + 1).to_be_bytes());
    }
    let mut out = Vec::new();
    writer.random_access(offsets[2], &mut out);
    let mfra = child(&out, b"mfra");
    let tfra = child(mfra, b"tfra");
    assert_eq!(&tfra[..16], &[1, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2]);
    assert_eq!(tfra.len(), 16 + 2 * 19);
    for (record, (time, at)) in tfra[16..].chunks_exact(19).zip(&entries) {
        assert_eq!(&record[..8], &time.to_be_bytes());
        assert_eq!(&record[8..16], &at.to_be_bytes());
        assert_eq!(&record[16..], &[1, 1, 1]);
    }
    assert_eq!(boxes(mfra).last().unwrap().0, *b"mfro");
    assert_eq!(&child(mfra, b"mfro")[4..], &(out.len() as u32).to_be_bytes());
    let mut scanned = Vec::new();
    random_access(1, &entries[..2], &mut scanned);
    assert_eq!(out, scanned);
}

#[test]
fn a_track_without_samples_writes_no_traf() {
    let mut writer = FragmentWriter::new(vec![video(), pcm()]).unwrap();
    let mut file = Vec::new();
    writer.init(&mut file);
    let first = file.len();
    writer.push_uniform(1, &[1, 0, 2, 0], 1).unwrap();
    assert_eq!(writer.push(1, &[3, 0, 4, 0], 1), Err(WriteError::NotUniform));
    assert_eq!(writer.push_uniform(1, &[5, 0], 1), Err(WriteError::NotUniform));
    writer.finish_fragment(first as u64, &[100, 1], &mut file).unwrap();
    let moof = child(&file[first..], b"moof");
    assert_eq!(boxes(moof).filter(|(kind, _)| kind == b"traf").count(), 1);
    let index = index(&file, first);
    assert!(index.tracks[0].runs.is_empty());
    assert_eq!(index.tracks[1].runs.len(), 1);
    assert_eq!(index.tracks[1].end_time, 1);
    let mut mfra = Vec::new();
    writer.random_access(u64::MAX, &mut mfra);
    assert_eq!(&child(child(&mfra, b"mfra"), b"tfra")[12..], &0u32.to_be_bytes());
    assert_eq!(writer.push(0, &[1], 99), Err(WriteError::TimeWentBack { track: 0 }));
    writer.push(0, &[2], 100).unwrap();
}

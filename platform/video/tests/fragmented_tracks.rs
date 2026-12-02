#![cfg(any(target_os = "macos", windows, target_os = "linux"))]

use makepad_video::{annex_b, nv12, VideoStreamEncoder, VideoStreamEncoderOptions};

#[test]
fn a_keyframe_only_stream_answers_each_picture() {
    const SIZE: (u32, u32) = (160, 64); // Minimum picture size of the HAL encoders.
    let (width, height) = SIZE;
    let options = VideoStreamEncoderOptions { width, height, keyint: 1, ..Default::default() };
    let mut encoder = VideoStreamEncoder::new(options).expect("open keyframe-only encoder");
    let mut frame = vec![128; nv12::nv12_frame_size(options.width, options.height)];
    let mut first = None;
    for i in 0..6 {
        frame[i * width as usize..(i + 1) * width as usize].fill(210);
        let pts = (i + 1) as i64 * 10_000_000 / i64::from(options.fps);
        let packets = encoder.push_frame_nv12(&frame, pts).unwrap();
        assert_eq!(packets.len(), 1, "packet count for picture {i}");
        let packet = &packets[0];
        assert!(packet.is_key, "picture {i} is a keyframe");
        assert_eq!(packet.pts_100ns, pts, "PTS for picture {i}");
        let mut sample = Vec::new();
        let sets = annex_b::avc_sample_into(&packet.data, &mut sample);
        assert!(!sets.sps.is_empty() && !sets.pps.is_empty(), "picture {i} carries both parameter sets");
        let config = annex_b::avc_decoder_config(&sets.sps, &sets.pps).unwrap();
        assert_eq!(&config, first.get_or_insert_with(|| config.clone()), "parameter sets changed at picture {i}");
    }
    assert!(encoder.flush().unwrap().is_empty(), "the six synchronous pushes returned every packet");
    assert_eq!(encoder.in_flight(), 0, "all six pictures finished encoding");
}

#[cfg(target_os = "macos")]
mod avfoundation {
    use super::*;
    use makepad_mp4_index::{aac_track, audio_edit, parse_box_header, Fragments};
    use makepad_mp4_write::{FragmentWriter, TrackKind, TrackSpec};
    use makepad_video::{
        PcmAudioTrackOptions, VideoFileCodec, VideoFileDecoder, VideoFileEncoder,
        VideoFileEncoderOptions, VideoFileError,
    };
    use std::fs;
    use std::path::{Path, PathBuf};

    const WIDTH: u32 = 64;
    const HEIGHT: u32 = 48;
    const FPS: u32 = 8;
    const RATE: u32 = 48_000;
    const BITRATE: u32 = 192_000;
    const FRAGMENTS: usize = 3;
    const PICTURES_PER_FRAGMENT: usize = FPS as usize / 2;
    const FRAMES_PER_FRAGMENT: usize = RATE as usize / 2;
    const PICTURES: usize = FRAGMENTS * PICTURES_PER_FRAGMENT;
    const TICKS_PER_PICTURE: u64 = 10_000_000 / FPS as u64;
    const SIGNAL_PERIOD: usize = 127;

    // The probe owns this freshly created directory through decoding and all assertions.
    struct ProbeDir(PathBuf);

    impl Drop for ProbeDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0) {
                eprintln!("could not remove probe directory: {err}");
            }
        }
    }

    fn pictures() -> (TrackSpec, Vec<Vec<u8>>) {
        let mut encoder = VideoStreamEncoder::new(VideoStreamEncoderOptions {
            width: WIDTH, height: HEIGHT, fps: FPS, keyint: 1, ..Default::default()
        }).unwrap();
        let mut avcc = Vec::new();
        let mut samples = Vec::new();
        let mut frame = vec![128; nv12::nv12_frame_size(WIDTH, HEIGHT)];
        for i in 0..PICTURES {
            frame[..(WIDTH * HEIGHT) as usize].fill(24 + i as u8 * 16);
            let pts = (i as u64 * TICKS_PER_PICTURE) as i64;
            let packets = encoder.push_frame_nv12(&frame, pts).unwrap();
            assert_eq!(packets.len(), 1, "probe input picture {i}");
            assert!(packets[0].is_key);
            let mut sample = Vec::new();
            let sets = annex_b::avc_sample_into(&packets[0].data, &mut sample);
            if i == 0 {
                avcc = annex_b::avc_decoder_config(&sets.sps, &sets.pps).unwrap();
            }
            samples.push(sample);
        }
        let video = TrackSpec {
            kind: TrackKind::Avc { width: WIDTH as u16, height: HEIGHT as u16, avcc },
            timescale: 10_000_000, enabled: true, alternate_group: 0,
        };
        (video, samples)
    }

    fn moov(mut bytes: &[u8]) -> &[u8] {
        loop {
            let header = parse_box_header(bytes, 0).unwrap();
            let size = header.size.map_or(bytes.len(), |n| usize::try_from(n).unwrap());
            let (whole, rest) = bytes.split_at(size);
            if &header.kind == b"moov" {
                return &whole[header.header_len as usize..];
            }
            bytes = rest;
        }
    }

    fn aac_packets(path: &Path, pcm: &[i16]) -> (TrackSpec, Vec<Vec<u8>>) {
        let options = VideoFileEncoderOptions {
            codec: VideoFileCodec::H264, width: WIDTH, height: HEIGHT, fps_num: FPS, fps_den: 1,
            audio: Some(PcmAudioTrackOptions { channels: 2, sample_rate: RATE, aac_bitrate_bps: BITRATE }),
            ..Default::default()
        };
        let mut encoder = VideoFileEncoder::new(path.to_str().unwrap(), options).unwrap();
        let frame = vec![128; nv12::nv12_frame_size(WIDTH, HEIGHT)];
        for _ in 0..PICTURES {
            encoder.push_frame_nv12(&frame, None).unwrap();
        }
        // PCM has the signal on the left. Put it on the right for AAC to identify the selected track.
        let right: Vec<i16> = pcm.chunks_exact(2).flat_map(|p| [p[1], p[0]]).collect();
        encoder.push_audio_i16(&right).unwrap();
        encoder.finish().unwrap();

        let bytes = fs::read(path).unwrap();
        let moov = moov(&bytes);
        let aac = aac_track(moov).unwrap().expect("AAC from the platform file encoder");
        assert_eq!((aac.object_type, aac.channels, aac.sample_rate, aac.timescale), (2, 2, RATE, RATE));
        let priming = audio_edit(moov).unwrap().map_or(0, |edit| edit.in_samples(RATE).0);
        let track = TrackSpec {
            kind: TrackKind::Aac { channels: 2, config: aac.config, bitrate_bps: BITRATE, priming: priming.try_into().unwrap() },
            timescale: RATE, enabled: true, alternate_group: 1,
        };
        let packets = aac.samples.iter().map(|s| {
            let start = s.offset as usize;
            bytes[start..start + s.size as usize].to_vec()
        }).collect();
        (track, packets)
    }

    fn write_movies(dir: &Path, pcm: &[i16]) {
        let (video, pictures) = pictures();
        let (aac, packets) = aac_packets(&dir.join("source.mp4"), pcm);
        let sound = TrackSpec {
            kind: TrackKind::Pcm { channels: 2, bits: 16 }, timescale: RATE, enabled: true, alternate_group: 0,
        };
        let alternate = TrackSpec { enabled: false, alternate_group: 1, ..sound.clone() };
        let TrackKind::Aac { priming, .. } = aac.kind else { unreachable!() };
        let mut s3 = FragmentWriter::new(vec![video.clone(), aac, alternate]).unwrap();
        let mut s2 = FragmentWriter::new(vec![video, sound]).unwrap();
        let (mut with_aac, mut pcm_only) = (Vec::new(), Vec::new());
        s3.init(&mut with_aac);
        let first_fragment = with_aac.len() as u64;
        s2.init(&mut pcm_only);
        let mut packets = packets.into_iter().peekable();
        let mut aac_time = 0u64;
        let mut cut = 0;
        for (fragment, group) in pictures.chunks_exact(PICTURES_PER_FRAGMENT).enumerate() {
            let first = fragment * PICTURES_PER_FRAGMENT;
            for (i, sample) in group.iter().enumerate() {
                let time = (first + i) as u64 * TICKS_PER_PICTURE;
                s3.push(0, sample, time).unwrap();
                s2.push(0, sample, time).unwrap();
            }
            let video_end = (first + group.len()) as u64 * TICKS_PER_PICTURE;
            let pcm_end = (fragment + 1) * FRAMES_PER_FRAGMENT;
            let pcm_bytes: Vec<u8> = pcm[2 * (pcm_end - FRAMES_PER_FRAGMENT)..2 * pcm_end].iter()
                .flat_map(|s| s.to_le_bytes()).collect();
            s3.push_uniform(2, &pcm_bytes, FRAMES_PER_FRAGMENT as u32).unwrap();
            s2.push_uniform(1, &pcm_bytes, FRAMES_PER_FRAGMENT as u32).unwrap();
            // Commit whole AAC-LC packets while recording. On flush, omit padding-only
            // packets and end the last sample at the end of priming plus the real sound.
            let media_end = u64::from(priming) + pcm_end as u64;
            while let Some(packet) = packets.peek() {
                let end = aac_time + 1024;
                if aac_time >= media_end || (fragment + 1 < FRAGMENTS && end > pcm_end as u64) {
                    break;
                }
                s3.push(1, packet, aac_time).unwrap();
                aac_time = end;
                packets.next();
            }
            let ends = [video_end, aac_time.min(media_end), pcm_end as u64];
            s3.finish_fragment(with_aac.len() as u64, &ends, &mut with_aac).unwrap();
            s2.finish_fragment(pcm_only.len() as u64, &[video_end, pcm_end as u64], &mut pcm_only).unwrap();
            if fragment == 1 { cut = with_aac.len(); }
        }
        fs::write(dir.join("growing.mp4"), &with_aac).unwrap();
        let mut shortened = with_aac[..cut].to_vec();
        s3.random_access(cut as u64, &mut shortened);
        fs::write(dir.join("cut.mp4"), shortened).unwrap();
        s3.random_access(with_aac.len() as u64, &mut with_aac);
        let mut index = Fragments::new(moov(&with_aac), first_fragment).unwrap();
        let fragments = index.extend(with_aac.len() as u64, &mut |at, len| {
            Ok(with_aac[at as usize..at as usize + len].to_vec())
        }).expect("index the sealed file with AAC roll groups");
        assert_eq!(fragments, FRAGMENTS);
        assert_eq!(index.tracks[1].end_time, u64::from(priming) + (pcm.len() / 2) as u64,
            "the last AAC sample ends after the final input frame");
        fs::write(dir.join("s3.mp4"), with_aac).unwrap();
        s2.random_access(pcm_only.len() as u64, &mut pcm_only);
        fs::write(dir.join("s2.mp4"), pcm_only).unwrap();
    }

    fn read_video(path: &Path) -> Result<(usize, i64), VideoFileError> {
        let mut decoder = VideoFileDecoder::open(path.to_str().unwrap())?;
        let duration = decoder.info().duration_100ns;
        let mut count = 0;
        while decoder.next_frame()?.is_some() { count += 1; }
        Ok((count, duration))
    }

    const TICKS_PER_SECOND: i64 = 10_000_000;

    struct DecodedPcm {
        samples: Vec<i16>,
        first_pts_100ns: i64,
        contiguous: bool,
        duration_100ns: i64,
    }

    impl DecodedPcm {
        fn first_frame(&self) -> i64 {
            (self.first_pts_100ns as f64 * f64::from(RATE) / TICKS_PER_SECOND as f64).round() as i64
        }
    }

    fn read_pcm(mut decoder: VideoFileDecoder) -> Result<DecodedPcm, VideoFileError> {
        let mut pcm = Vec::new();
        let mut first_pts = None;
        let mut contiguous = true;
        let duration_100ns = decoder.info().duration_100ns;
        while let Some(chunk) = decoder.next_audio()? {
            if (chunk.channels, chunk.sample_rate) != (2, RATE) || chunk.samples.len() % 2 != 0 {
                return Err(VideoFileError::new(format!("unexpected audio chunk: {} channels, {} Hz, {} samples",
                    chunk.channels, chunk.sample_rate, chunk.samples.len())));
            }
            let first = *first_pts.get_or_insert(chunk.pts_100ns);
            // Compare against the cumulative frame count without rounding each chunk's duration.
            let elapsed = (i128::from(chunk.pts_100ns) - i128::from(first)) * i128::from(RATE);
            let expected = (pcm.len() / 2) as i128 * i128::from(TICKS_PER_SECOND);
            contiguous &= (elapsed - expected).abs() <= i128::from(TICKS_PER_SECOND);
            pcm.extend_from_slice(&chunk.samples);
        }
        let first_pts_100ns = first_pts.ok_or_else(|| VideoFileError::new("no decoded audio chunks"))?;
        Ok(DecodedPcm { samples: pcm, first_pts_100ns, contiguous, duration_100ns })
    }

    fn open_audio(path: &Path) -> Result<DecodedPcm, VideoFileError> {
        read_pcm(VideoFileDecoder::open_audio(path.to_str().unwrap())?)
    }

    fn has_aac_signal(samples: &[i16]) -> bool {
        let mut energy = [0u64; 2];
        for pair in samples.chunks_exact(2) {
            for i in 0..2 { energy[i] += u64::from(pair[i].unsigned_abs()); }
        }
        energy[1] > energy[0]
    }

    // Pearson correlation of decoded right[j] with source left[j + lag].
    // Only lag modulo the source's period is observable.
    fn sync_lag(decoded: &[i16], source: &[i16]) -> Option<usize> {
        const START: usize = 1024;
        const END: usize = 25024;
        let window = decoded.get(2 * START..2 * END)?;
        let n = (END - START) as f64;
        let mean = window.chunks_exact(2).map(|p| f64::from(p[1])).sum::<f64>() / n;
        let mut decoded_energy = 0.0;
        let mut phase_sum = [0.0; SIGNAL_PERIOD];
        let mut phase_count = [0.0; SIGNAL_PERIOD];
        for (offset, pair) in window.chunks_exact(2).enumerate() {
            let y = f64::from(pair[1]) - mean;
            decoded_energy += y * y;
            // Every j with this phase has the same reference amplitude at any given lag.
            let phase = (START + offset) % SIGNAL_PERIOD;
            phase_sum[phase] += y;
            phase_count[phase] += 1.0;
        }
        if decoded_energy == 0.0 { return None; }
        (0..SIGNAL_PERIOD).map(|lag| {
            let (mut dot, mut sum, mut squares) = (0.0, 0.0, 0.0);
            for phase in 0..SIGNAL_PERIOD {
                let x = f64::from(source[2 * ((phase + lag) % SIGNAL_PERIOD)]);
                dot += x * phase_sum[phase];
                sum += phase_count[phase] * x;
                squares += phase_count[phase] * x * x;
            }
            // y is already centered, so subtracting the reference mean leaves dot unchanged.
            let reference_energy = squares - sum * sum / n;
            (lag, dot / (decoded_energy * reference_energy).sqrt())
        }).max_by(|a, b| a.1.total_cmp(&b.1)).map(|(lag, _)| lag)
    }

    #[test]
    fn avfoundation_reads_a_fragmented_file() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("makepad-fragmented-tracks-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dir = ProbeDir(dir);
        let frames = FRAGMENTS * FRAMES_PER_FRAGMENT;
        let pcm: Vec<i16> = (0..frames).flat_map(|i| [((i % SIGNAL_PERIOD) as i16 - 63) * 128, 0]).collect();
        write_movies(&dir.0, &pcm);
        let s3 = dir.0.join("s3.mp4");
        let sealed = read_video(&s3);
        let growing = read_video(&dir.0.join("growing.mp4"));
        eprintln!("probe (a): (pictures, duration in 100 ns) with mfra {sealed:?}, without mfra {growing:?}");
        let combined = VideoFileDecoder::open(s3.to_str().unwrap()).and_then(read_pcm).map(|s| s.samples.len() / 2);
        eprintln!("probe (c): S3 with disabled ipcm, ordinary open and read: video {sealed:?}, audio frames {combined:?}");
        let cut = read_video(&dir.0.join("cut.mp4"));
        eprintln!("probe (d): cut after fragment 2 plus mfra (pictures, duration in 100 ns) {cut:?}");
        let s2 = dir.0.join("s2.mp4");
        let exact = open_audio(&s2).map(|s| (s.samples.len() / 2, s.samples == pcm));
        eprintln!("probe (e): S2 enabled ipcm (decoded frames, bit-exact) {exact:?}");

        let cases = [("source.mp4", frames), ("s3.mp4", frames), ("growing.mp4", frames), ("cut.mp4", 44_992)];
        eprintln!("file | frames | lag mod 127 | P | L | e | contiguous | duration_100ns");
        for (file, expected) in cases {
            let audio = open_audio(&dir.0.join(file)).unwrap();
            let frames = audio.samples.len() / 2;
            let lag = sync_lag(&audio.samples, &pcm).expect("correlate the right-channel AAC ramp");
            let l = [0i64, 2112, 4224].into_iter().find(|&l| l as usize % SIGNAL_PERIOD == lag)
                .unwrap_or_else(|| panic!("{file}: unexpected AAC lag {lag}"));
            let p = audio.first_frame();
            let error = p - l;
            eprintln!("{file} | {frames} | {lag} | {p} | {l} | {error} | {} | {}",
                audio.contiguous, audio.duration_100ns);
            assert!(has_aac_signal(&audio.samples), "{file}: expected AAC signal in the right channel");
            assert_eq!(frames, expected, "{file}: decoded AAC frames");
            assert_eq!(lag, 0, "{file}: decoded frame zero matches source frame zero");
            assert_eq!(error, 0, "{file}: AAC timeline error");
            assert!(audio.contiguous, "{file}: discontinuous AAC chunk timestamps");
        }

        let duration = PICTURES as i64 * TICKS_PER_PICTURE as i64;
        for result in [sealed.as_ref(), growing.as_ref()] {
            assert!(result.is_ok_and(|&(n, d)| n == PICTURES && d.abs_diff(duration) <= TICKS_PER_PICTURE),
                "probe (a): expected {PICTURES} pictures and {duration} ticks ± one picture, got {result:?}");
        }
        assert!(combined.as_ref().is_ok_and(|&n| n > 0), "probe (c): ordinary open/read with disabled ipcm: {combined:?}");
        assert!(cut.as_ref().is_ok_and(|&(n, _)| n == 2 * PICTURES_PER_FRAGMENT), "probe (d): {cut:?}");
    }
}

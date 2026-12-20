//! Round-trip tests for the low-latency stream codecs on macOS (VideoToolbox),
//! Windows (Media Foundation), and Linux (Vulkan Video encode, GStreamer decode).

use makepad_video::{VideoStreamEncoder, VideoStreamEncoderOptions};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use makepad_video::annex_b;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use makepad_video::{StreamVideoCodec, VideoStreamDecoder};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;

#[test]
fn vp8_roundtrip_or_explicit_refusal() {
    let options = VideoStreamEncoderOptions { width: WIDTH, height: HEIGHT, ..Default::default() };
    let encoder = VideoStreamEncoder::new_vp8(options);
    let decoder = makepad_video::VideoStreamDecoder::new_vp8();
    if !makepad_video::vp8_available() {
        assert!(encoder.is_err() || decoder.is_err());
        #[cfg(not(all(target_os = "linux", not(makepad_os))))]
        assert!(encoder.is_err() && decoder.is_err());
        return;
    }

    let mut encoder = encoder.unwrap();
    let mut decoder = decoder.unwrap();
    let pixels = (WIDTH * HEIGHT) as usize;
    let mut frame = vec![128; pixels * 3 / 2];
    let mut pictures = Vec::new();
    for i in 0..3 {
        if i == 1 { encoder.set_bitrate_kbps(1800); }
        if i == 2 { encoder.request_keyframe(); }
        let timestamp = i * 333_333;
        for (x, y) in frame[..pixels].iter_mut().enumerate() {
            *y = if (x % WIDTH as usize) < 160 { 32 + i as u8 } else { 216 };
        }
        let packets = encoder.push_frame_nv12(&frame, timestamp).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(encoder.in_flight(), 0);
        assert!(encoder.flush().unwrap().is_empty());
        let packet = &packets[0];
        assert_eq!(packet.pts_100ns, timestamp);
        assert_eq!(packet.is_key, i != 1);
        assert_eq!(packet.data[0] & 1 == 0, packet.is_key);
        if packet.is_key { assert_eq!(packet.data[3..6], [0x9d, 0x01, 0x2a]); }
        decoder.push_packet_into(&packet.data, timestamp, &mut pictures).unwrap();
    }
    decoder.flush_into(&mut pictures).unwrap();
    assert_eq!(pictures.len(), 3);
    for (i, picture) in pictures.iter().enumerate() {
        assert_eq!((picture.width, picture.height, picture.pts_100ns), (WIDTH, HEIGHT, i as i64 * 333_333));
        assert_eq!(picture.nv12.len(), frame.len());
        assert!(picture.nv12[20].abs_diff(32 + i as u8) < 3);
        assert!(picture.nv12[200].abs_diff(216) < 3);
    }
    eprintln!("{} VP8 key/delta/forced key roundtrip", encoder.description());
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
const FRAME_COUNT: usize = 30;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
const FPS: u32 = 30;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
const HNS_PER_FRAME: i64 = 10_000_000 / FPS as i64;

#[cfg(any(target_os = "macos", target_os = "windows"))]
/// A moving diagonal gradient — visually distinct frame to frame (encoder
/// motion estimation actually has something to do) and cheap to generate.
fn synthetic_frame_rgb8(frame_index: usize) -> Vec<u8> {
    sized_frame_rgb8(WIDTH as usize, HEIGHT as usize, frame_index)
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn sized_frame_rgb8(width: usize, height: usize, frame_index: usize) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 3];
    let shift = (frame_index * 4) as i32;
    for y in 0..height {
        for x in 0..width {
            let idx = (y * width + x) * 3;
            out[idx] = ((x as i32 + shift) % 256) as u8;
            out[idx + 1] = (y % 256) as u8;
            out[idx + 2] = (((x + y) as i32 + shift * 2) % 256) as u8;
        }
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn psnr(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let sum_sq: f64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            let d = x as f64 - y as f64;
            d * d
        })
        .sum();
    let mse = sum_sq / a.len() as f64;
    if mse <= 0.0 {
        return 100.0;
    }
    20.0 * 255f64.log10() - 10.0 * mse.log10()
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn keyint_zero_keys_only_the_start_and_each_request() {
    // 720p for 3 s: an encoder left to its own interval keys in that (the NVIDIA MFT: about
    // every second at this size)
    const UNASKED: usize = 90;
    let (w, h) = (1280, 720);
    let mut encoder = VideoStreamEncoder::new(VideoStreamEncoderOptions {
        codec: StreamVideoCodec::H264,
        width: w as u32,
        height: h as u32,
        fps: FPS,
        bitrate_kbps: 1_500,
        keyint: 0,
        low_latency: true, full_chroma: false, constrained_baseline: false,
    })
    .expect("encoder creation");
    let mut keys = Vec::new();
    for index in 0..UNASKED {
        let packets = encoder.push_frame_rgb8(&sized_frame_rgb8(w, h, index), index as i64 * HNS_PER_FRAME).expect("encode");
        keys.extend(packets.iter().filter(|p| p.is_key).map(|p| p.pts_100ns / HNS_PER_FRAME));
    }
    assert_eq!(keys, [0], "keyint 0: a key frame at the start only, unasked ({})", encoder.description());
    encoder.request_keyframe();
    let forced = encoder.push_frame_rgb8(&sized_frame_rgb8(w, h, UNASKED), UNASKED as i64 * HNS_PER_FRAME).expect("forced keyframe encode");
    assert!(forced.iter().any(|p| p.is_key), "request_keyframe() did not force a keyframe");
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn encode_decode_round_trip_psnr_and_keyframes() {
    let mut encoder = VideoStreamEncoder::new(VideoStreamEncoderOptions {
        codec: StreamVideoCodec::H264,
        width: WIDTH,
        height: HEIGHT,
        fps: FPS,
        bitrate_kbps: 4_000,
        keyint: FRAME_COUNT as u32, // one GOP for this test, forced keyframe below exercises a second
        low_latency: true, full_chroma: false, constrained_baseline: false,
    })
    .expect("encoder creation");

    let sources: Vec<Vec<u8>> = (0..FRAME_COUNT).map(synthetic_frame_rgb8).collect();

    let mut packets = Vec::new();
    for (index, frame) in sources.iter().enumerate() {
        let pts = index as i64 * HNS_PER_FRAME;
        let mut produced = encoder.push_frame_rgb8(frame, pts).expect("encode frame");
        packets.append(&mut produced);
    }

    assert!(!packets.is_empty(), "encoder produced no packets at all");
    let first = &packets[0];
    assert!(first.is_key, "the very first packet must be a keyframe");
    // The Media Foundation encoder opens every access unit with an access
    // unit delimiter (NAL 9); VideoToolbox does not. Neither carries
    // meaning for the decoder, so the parameter sets are checked after it.
    let first_nals: Vec<&[u8]> = annex_b::split_annex_b(&first.data)
        .into_iter()
        .filter(|nal| annex_b::nal_unit_type(nal) != 9)
        .collect();
    assert!(!first_nals.is_empty(), "keyframe packet has no NAL units");
    assert_eq!(
        annex_b::nal_unit_type(first_nals[0]),
        annex_b::NAL_TYPE_SPS,
        "a keyframe packet must start with SPS"
    );
    assert!(
        first_nals.iter().any(|nal| annex_b::nal_unit_type(nal) == annex_b::NAL_TYPE_PPS),
        "a keyframe packet must carry a PPS"
    );
    assert!(
        first_nals.iter().any(|nal| annex_b::nal_unit_type(nal) == annex_b::NAL_TYPE_IDR),
        "a keyframe packet must carry an IDR slice"
    );

    // One more frame past the GOP so the decoder has a next access unit to
    // close the last picture with (the forced-keyframe behaviour has its
    // own test).
    encoder.request_keyframe();
    let extra_pts = FRAME_COUNT as i64 * HNS_PER_FRAME;
    let extra_frame = synthetic_frame_rgb8(FRAME_COUNT);
    let forced = encoder.push_frame_rgb8(&extra_frame, extra_pts).expect("extra frame encode");

    // Decode everything (including the extra packet) back.
    let mut decoder = VideoStreamDecoder::new(StreamVideoCodec::H264).expect("decoder creation");
    let mut decoded_by_pts = std::collections::HashMap::new();
    let mut streamed = 0usize;
    for packet in packets.iter().chain(forced.iter()) {
        for frame in decoder.push_packet(&packet.data, packet.pts_100ns).expect("decode packet") {
            streamed += 1;
            decoded_by_pts.insert(frame.pts_100ns, frame);
        }
    }
    let flushed = decoder.flush().expect("decoder flush");
    eprintln!("round trip: {streamed} pictures while streaming, {} on flush", flushed.len());
    for frame in flushed {
        decoded_by_pts.insert(frame.pts_100ns, frame);
    }

    assert!(
        decoded_by_pts.len() >= FRAME_COUNT - 1,
        "decoded {} frames, expected at least {}",
        decoded_by_pts.len(),
        FRAME_COUNT - 1
    );

    let mut checked = 0usize;
    let mut psnr_sum = 0.0;
    for (index, source) in sources.iter().enumerate() {
        let pts = index as i64 * HNS_PER_FRAME;
        let Some(decoded) = decoded_by_pts.get(&pts) else { continue };
        assert_eq!(decoded.width, WIDTH);
        assert_eq!(decoded.height, HEIGHT);
        let decoded_rgb = decoded.to_rgb8();
        assert_eq!(decoded_rgb.len(), source.len());
        let db = psnr(source, &decoded_rgb);
        psnr_sum += db;
        checked += 1;
        assert!(db > 30.0, "frame {index} PSNR {db:.2} dB too low");
    }
    assert!(checked >= FRAME_COUNT - 1, "only compared {checked} frames against source");
    eprintln!("stream_codec round trip: {checked} frames, avg PSNR {:.2} dB", psnr_sum / checked as f64);

    drop(decoder);
    let mut decoder = VideoStreamDecoder::new(StreamVideoCodec::H264).expect("second decoder creation");
    decoder.recycle(Vec::new());
    // Leave an existing picture in out to check that both entry points append.
    let mut out = vec![decoded_by_pts.values().next().unwrap().clone()];
    let prefix = out[0].nv12.as_ptr();
    let mut recycled = None;
    for packet in packets.iter().chain(&forced).map(Some).chain(std::iter::once(None)) {
        if let Some(packet) = packet {
            decoder.push_packet_into(&packet.data, packet.pts_100ns, &mut out).expect("decode into reused output");
            // Recycle before submitting another picture. The first pass above
            // tests pipelined submissions without a drain between them.
            #[cfg(target_os = "macos")]
            decoder.flush_into(&mut out).expect("complete this asynchronous decode");
        } else {
            decoder.flush_into(&mut out).expect("flush into reused output");
        }
        assert_eq!(out.first().map(|f| f.nv12.as_ptr()), Some(prefix), "decode must preserve the output prefix");
        for frame in out.drain(1..) {
            let pts = frame.pts_100ns;
            let expected = decoded_by_pts.remove(&pts).unwrap_or_else(|| panic!("unexpected recycled picture at {pts}"));
            assert!(frame.nv12 == expected.nv12, "recycled NV12 differs at {pts}");
            assert_eq!(decoder.allocated_buffers(), 1, "the first picture should supply every later buffer, at {pts}");
            if let Some(ptr) = recycled {
                assert_eq!(frame.nv12.as_ptr(), ptr, "the buffer returned by the previous picture must be reused at {pts}");
            }
            recycled = Some(frame.nv12.as_ptr());
            decoder.recycle(frame.nv12);
        }
    }
    assert!(decoded_by_pts.is_empty(), "the recycling decoder missed {} reference pictures", decoded_by_pts.len());
}

/// A live viewer shows each access unit's picture from its own push, with no flush or poll:
/// a key frame alone (a still screen) shows at once, and during motion no push returns the
/// previous unit's picture.
#[cfg(target_os = "macos")]
#[test]
fn low_latency_single_keyframe_returns_picture_immediately_without_flush() {
    for codec in [StreamVideoCodec::H264, StreamVideoCodec::Hevc] {
        let mut encoder = match VideoStreamEncoder::new(VideoStreamEncoderOptions {
            codec,
            width: WIDTH,
            height: HEIGHT,
            fps: FPS,
            bitrate_kbps: 4_000,
            keyint: 0,
            low_latency: true, full_chroma: false, constrained_baseline: false,
        }) {
            Ok(encoder) => encoder,
            Err(err) if codec == StreamVideoCodec::Hevc => {
                eprintln!("no HEVC stream encoder: {}", err.context);
                continue;
            }
            Err(err) => panic!("H.264 stream encoder: {}", err.context),
        };
        let sources: Vec<Vec<u8>> = (0..4).map(synthetic_frame_rgb8).collect();
        let mut packets = Vec::new();
        for (index, source) in sources.iter().enumerate() {
            packets.extend(encoder.push_frame_rgb8(source, index as i64 * HNS_PER_FRAME).expect("encode frame"));
        }
        assert!(packets.first().is_some_and(|p| p.is_key), "{codec:?}: the stream starts with a key frame");
        for gpu in [false, true] {
            let decoder = if gpu { VideoStreamDecoder::new_low_latency_gpu(codec) } else { VideoStreamDecoder::new_low_latency(codec) };
            let mut decoder = decoder.expect("low-latency decoder");
            for (i, packet) in packets.iter().enumerate() {
                let frames = decoder.push_packet(&packet.data, packet.pts_100ns).expect("decode packet");
                assert_eq!(frames.len(), 1, "{codec:?} gpu {gpu}: push {i} returned {} pictures", frames.len());
                let frame = &frames[0];
                assert_eq!(frame.pts_100ns, packet.pts_100ns, "{codec:?} gpu {gpu}: push {i} returned another unit's picture");
                assert_eq!((frame.width, frame.height, frame.gpu.is_some()), (WIDTH, HEIGHT, gpu), "{codec:?} picture {i}");
                if !gpu {
                    let index = (packet.pts_100ns / HNS_PER_FRAME) as usize;
                    let db = psnr(&sources[index], &frame.to_rgb8());
                    assert!(db > 30.0, "{codec:?} picture {i}: PSNR {db:.2} dB");
                }
            }
        }
    }
}

/// The HAL's encoder is hardware the box may not have: it comes up, or says why not.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_hal_stream_encoder_comes_up_or_says_why() {
    if let Err(err) = VideoStreamEncoder::new(VideoStreamEncoderOptions {
        width: WIDTH,
        height: HEIGHT,
        ..Default::default()
    }) {
        assert!(!err.context.is_empty());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_even_width_off_the_texel_grain_streams_at_its_own_size() {
    // 310 = 4 * 77 + 2: a viewer's panel width the Linux encoder once refused (its packed rows
    // are whole BGRA8 texels); the stream must come back at exactly the asked size.
    let (width, height) = (310, 194);
    let mut encoder = match VideoStreamEncoder::new(VideoStreamEncoderOptions {
        codec: StreamVideoCodec::H264,
        width,
        height,
        fps: FPS,
        bitrate_kbps: 2_000,
        keyint: 0,
        low_latency: true,
        full_chroma: false, constrained_baseline: false,
    }) {
        Ok(encoder) => encoder,
        Err(err) => {
            assert!(!err.context.contains("multiple of 4"), "rejected an even width: {}", err.context);
            eprintln!("stream encoder unavailable: {}", err.context);
            return;
        }
    };
    eprintln!("stream encoder: {}", encoder.description());

    let mut sources = std::collections::BTreeMap::new();
    let mut packets = Vec::new();
    for index in 0..4 {
        let pts = index as i64 * HNS_PER_FRAME;
        let source = sized_frame_rgb8(width as usize, height as usize, index);
        packets.extend(encoder.push_frame_rgb8(&source, pts).expect("encode frame"));
        sources.insert(pts, source);
    }

    let mut decoder = VideoStreamDecoder::new(StreamVideoCodec::H264).expect("decoder creation");
    let mut decoded = Vec::new();
    let packet_count = packets.len();
    for packet in packets {
        decoded.extend(decoder.push_packet(&packet.data, packet.pts_100ns).expect("decode packet"));
    }
    // The Linux decoder delivers asynchronously. Each flush waits up to 20 ms for a picture.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        decoded.extend(decoder.flush().expect("decoder flush"));
        if decoded.len() >= sources.len() || std::time::Instant::now() >= deadline {
            break;
        }
    }
    assert!(decoded.len() >= 3, "decoded {} of four frames from {packet_count} packets", decoded.len());
    for frame in decoded {
        let pts = frame.pts_100ns;
        assert_eq!((frame.width, frame.height), (width, height), "picture size at {pts}");
        let source = sources.remove(&pts).unwrap_or_else(|| panic!("unexpected picture timestamp {pts}"));
        let db = psnr(&source, &frame.to_rgb8());
        assert!(db > 30.0, "picture at {pts} has PSNR {db:.2} dB");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_end_nal_with_bytes_after_it_never_reaches_h264parse() {
    // An SPS, then an end of stream or end of sequence with four bytes after it in the same unit:
    // GStreamer's h264parse (1.28.7) read NULL on either and killed the process. The decoder drops
    // both NALs before its appsrc.
    if !VideoStreamDecoder::decodes(StreamVideoCodec::H264) {
        eprintln!("no GStreamer H.264 decoder");
        return;
    }
    let sps = [0, 0, 1, 0x67, 0x00, 0x00, 0x00, 0xac, 0x00, 0x8d, 0x78, 0xcc];
    let mut decoder = VideoStreamDecoder::new_low_latency(StreamVideoCodec::H264).expect("decoder creation");
    let mut out = Vec::new();
    for (pts, end) in [(0, 0x0b), (HNS_PER_FRAME, 0x0a)] {
        let unit = [&sps[..], &[0, 0, 1, end, 0, 0, 0, 0]].concat();
        let _ = decoder.push_packet_into(&unit, pts, &mut out);
    }
    let _ = decoder.flush_into(&mut out);
    assert!(out.is_empty(), "a parameter set alone made {} pictures", out.len());
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux", target_os = "android")))]
#[test]
fn stream_codec_is_explicitly_unsupported_elsewhere() {
    let Err(err) = VideoStreamEncoder::new(VideoStreamEncoderOptions {
        width: WIDTH,
        height: HEIGHT,
        ..Default::default()
    }) else {
        panic!("a stream encoder came up where none is implemented")
    };
    assert!(err.context.contains("not implemented"));
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
#[test]
fn aac_from_our_own_encoder_decodes() {
    use makepad_mp4_index::{aac_track, audio_edit, locate_moov};
    use makepad_video::{
        AudioStreamDecoder, CloseRequest, PcmAudioTrackOptions, VideoFileCodec,
        VideoFileEncoder, VideoFileEncoderOptions,
    };

    const RATE: u32 = 48_000;
    const TONES: [(f64, f64); 2] = [(440.0, 8_000.0), (660.0, 4_000.0)];
    let probe = std::time::Instant::now();
    let available = AudioStreamDecoder::decodes_aac();
    eprintln!("AAC capability {available} in {:?}", probe.elapsed());

    let path = std::env::temp_dir().join(format!("stream-codec-aac-{}.mp4", std::process::id()));
    let mut encoder = VideoFileEncoder::new(path.to_str().unwrap(), VideoFileEncoderOptions {
        codec: VideoFileCodec::H264,
        width: 64, height: 48, fps_num: 1, fps_den: 1,
        audio: Some(PcmAudioTrackOptions { sample_rate: RATE, channels: 2, aac_bitrate_bps: 128_000 }),
        ..Default::default()
    }).expect("open encoder with stereo AAC");
    encoder.push_frame_nv12(&[128; 64 * 48 * 3 / 2], None).expect("one second of video");
    let tone: Vec<i16> = (0..RATE).flat_map(|n| {
        TONES.map(|(hz, amplitude)| {
            let phase = std::f64::consts::TAU * hz * f64::from(n) / f64::from(RATE);
            (phase.sin() * amplitude).round() as i16
        })
    }).collect();
    encoder.push_audio_i16(&tone).expect("one second of stereo PCM");
    encoder.finish().expect("finish MP4");
    let file = std::fs::read(&path).expect("read recording");
    std::fs::remove_file(path).expect("remove recording");

    let header = locate_moov(file.len() as u64, &mut |at, len| {
        let bytes = &file[at as usize..];
        Ok(bytes[..len.min(bytes.len())].to_vec())
    }).expect("locate recording moov");
    let start = header.offset as usize;
    let end = header.size.map_or(file.len(), |size| start + size as usize);
    let moov = &file[start + header.header_len as usize..end];
    let track = aac_track(moov).expect("index audio").expect("AAC track");
    let edit = audio_edit(moov).expect("read audio edit").map(|edit| edit.in_samples(RATE));
    let durations: Vec<_> = track.samples.iter().map(|sample| sample.duration).collect();
    eprintln!("AAC recording: edit {edit:?} in samples at {RATE} Hz, {} packets, durations in {} Hz ticks: {durations:?}", durations.len(), track.timescale);
    assert!(available, "{}", if cfg!(target_os = "linux") {
        "missing an AAC pipeline element (appsrc, aacparse, avdec_aac, audioconvert or appsink)"
    } else if cfg!(target_os = "macos") {
        "the AudioToolbox AAC converter cannot be created"
    } else {
        "the Microsoft AAC decoder cannot be created"
    });
    let decode_from = |first: usize| {
        let open = std::time::Instant::now();
        let mut decoder = AudioStreamDecoder::new_aac(&track.config, track.sample_rate, track.channels, CloseRequest::default())
            .expect("open AAC stream decoder");
        eprintln!("AAC decoder opened at packet {first} in {:?}", open.elapsed());
        assert_eq!(decoder.output_format(), None, "format before decoding");
        let mut raw = Vec::new();
        let mut dts: i64 = track.samples[..first].iter().map(|s| i64::from(s.duration)).sum();
        for sample in &track.samples[first..] {
            let start = sample.offset as usize;
            let frame = &file[start..start + sample.size as usize];
            let pts = (dts + i64::from(sample.cts)) * 10_000_000 / i64::from(track.timescale);
            decoder.push_packet_into(frame, pts, &mut raw).expect("push AAC frame");
            dts += i64::from(sample.duration);
        }
        decoder.flush_into(&mut raw).expect("drain decoder");
        assert_eq!(decoder.output_format(), Some((RATE, 2)), "negotiated PCM format");
        assert_eq!(raw.len() % 2, 0, "incomplete stereo frame");
        raw
    };
    const FRAMES_PER_PACKET: usize = 1024; // AAC-LC
    let packets = track.samples.len();
    let middle = packets / 2;
    let raw = decode_from(0);
    let tail = decode_from(middle);
    let raw_frames = raw.len() / 2;
    let tail_frames = tail.len() / 2;
    eprintln!("AAC full decode {raw_frames} frames from {packets} packets; mid-stream {tail_frames} from {} packets", packets - middle);
    assert_eq!(raw_frames, packets * FRAMES_PER_PACKET, "raw frames from the whole track");
    assert_eq!(tail_frames, (packets - middle) * FRAMES_PER_PACKET, "raw frames from the mid-stream open");

    // The filter bank needs history at a new start. Beyond two AAC frames the
    // same track position must carry the same signal in each channel.
    let settle = 2048;
    assert!(tail_frames > settle, "mid-stream decode must extend past the filter bank warmup");
    let reference = &raw[2 * (middle * FRAMES_PER_PACKET + settle)..];
    let mut peak = [0.0f32; 2];
    for (a, b) in tail[2 * settle..].chunks_exact(2).zip(reference.chunks_exact(2)) {
        for ch in 0..2 {
            let difference = (a[ch] - b[ch]).abs();
            assert!(difference.is_finite(), "non-finite sample in channel {ch}");
            peak[ch] = peak[ch].max(difference);
        }
    }
    eprintln!("AAC mid-stream peak absolute difference by channel: {peak:?}");
    assert!(peak.iter().all(|&d| d <= 0.01), "mid-stream PCM differs at the same track position: {peak:?}");
    // Measure the raw PCM too if the muxer omitted the edit, so a failure reports the recording.
    let pcm = match edit {
        Some((skip, take)) => {
            let start = skip.min(raw_frames as u64);
            let end = start.saturating_add(take).min(raw_frames as u64);
            &raw[2 * start as usize..2 * end as usize]
        }
        None => &raw[..],
    };
    let frames = pcm.len() / 2;
    eprintln!("AAC at {RATE} Hz stereo: {raw_frames} raw frames/channel, edit {edit:?}, {frames} frames/channel after edit");
    // Measure the middle half of the tone to exclude the encoder's startup and padding.
    let steady = &pcm[2 * (frames / 4)..2 * (frames * 3 / 4)];
    let sample_count = steady.len() / 2;
    assert!(sample_count >= 2, "too few PCM frames to measure the tone: {frames}");
    for (ch, (expected_hz, amplitude)) in TONES.into_iter().enumerate() {
        let mut crossings = steady.chunks_exact(2).zip(steady[2..].chunks_exact(2)).enumerate()
            .filter_map(|(i, (a, b))| (a[ch] <= 0.0 && b[ch] > 0.0).then_some(i));
        let first = crossings.next().expect("tone crosses zero");
        let (cycles, last) = crossings.fold((0, first), |(count, _), i| (count + 1, i));
        assert!(cycles > 0, "channel {ch} has no complete tone cycle");
        let hz = f64::from(cycles) * f64::from(RATE) / (last - first) as f64;
        let mean_square = steady.chunks_exact(2).map(|frame| f64::from(frame[ch]).powi(2)).sum::<f64>() / sample_count as f64;
        let dbfs = 10.0 * mean_square.log10();
        let input_dbfs = 20.0 * (amplitude / 32768.0 / std::f64::consts::SQRT_2).log10();
        eprintln!("channel {ch}: {hz:.2} Hz, {dbfs:.3} dBFS RMS (input {input_dbfs:.3} dBFS)");
        assert!((hz - expected_hz).abs() <= expected_hz * 0.02, "channel {ch}: {hz} Hz, expected {expected_hz}");
        assert!((dbfs - input_dbfs).abs() <= 1.0, "channel {ch}: {dbfs} dBFS, expected {input_dbfs}");
    }
    // The Media Foundation writer records 47 full packets for this second with no edit list.
    const RECORDER_WRITES_EDIT: bool = cfg!(target_os = "linux");
    if RECORDER_WRITES_EDIT {
        assert!(edit.is_some(), "recording has no audio edit list: {raw_frames} raw frames/channel");
        assert!(frames.abs_diff(RATE as usize) <= 1024, "{frames} frames/channel after edit, {raw_frames} raw");
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
#[test]
fn a_closed_request_ends_the_flush() {
    use makepad_video::{AudioStreamDecoder, CloseRequest};

    let close = CloseRequest::default();
    close.close();
    // AudioSpecificConfig for AAC-LC, 48 kHz, two channels.
    let mut decoder = AudioStreamDecoder::new_aac(&[0x11, 0x90], 48_000, 2, close).expect("open decoder");
    let error = decoder.flush_into(&mut Vec::new()).expect_err("flush must observe close");
    assert_eq!(error.context, "AAC decoder closed");
}

#![forbid(unsafe_code)]

use crate::audio_dec::{append_ogg_packet, resample_to_48k_stereo, split_xiph_vorbis_headers, ChannelOrder, HostAudioDecoder, StereoResampler};
use crate::audio_mixer::{AecRenderTap, MIXER_SAMPLE_RATE};
use crate::{
    make_native_gpu_surface, HostMediaBackend, HostMediaOptions, NativeHwFrameLease,
    NativeSurfaceKind,
};
use makepad_opus::{Bandwidth, Channels as OpusChannels, Encoder, EncoderConfig, FrameSize};
use makepad_video::{
    StreamVideoCodec, VideoStreamDecoder, VideoStreamEncoder, VideoStreamEncoderOptions,
};
use makepad_web_types::media::{
    AudioCodecConfig, AudioCodecKind, AudioRenderSource, EncodedAudioPacket, MediaAudioTap, EncodedVideoPacket, FrameLease,
    MediaDecodeBackend, MediaDecoderSession, VideoCodecConfig, VideoCodecKind, VideoColorSpace,
    VideoFrameBacking, VideoHandle, VideoPixelLayout,
};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use makepad_lock_free::UiCell;
use std::time::{Duration, Instant};

#[test]
fn media_host_opus_roundtrip_and_preskip() {
    let backend = HostMediaBackend::new();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mut session = backend
        .create_session(
            VideoHandle(1),
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .expect("create session");

    let pre_skip = 312u32;
    session
        .configure_audio(
            AudioCodecConfig {
                codec: AudioCodecKind::Opus,
                sample_rate: 48_000,
                channels: 2,
                pre_skip_frames: pre_skip,
                output_gain_q8: 0,
                extra_data: Vec::new(),
            },
            1,
        )
        .expect("configure opus");

    let mut enc = Encoder::new(EncoderConfig {
        channels: OpusChannels::Stereo,
        bandwidth: Bandwidth::Full,
        frame: FrameSize::Ms20,
        bitrate: 96_000,
    });

    // Encode 5 stereo 20 ms (960-frame) sine-wave packets at 48 kHz.
    let mut pkt_buf = [0u8; 1276];
    let mut phase = 0.0f32;
    for i in 0..5u64 {
        let mut pcm = vec![0.0f32; 960 * 2];
        for f in 0..960 {
            let s = (phase * std::f32::consts::TAU).sin() * 0.5;
            pcm[f * 2] = s;
            pcm[f * 2 + 1] = -s;
            phase += 440.0 / 48_000.0;
        }
        let n = enc.encode(&pcm, &mut pkt_buf);
        session
            .push_audio(EncodedAudioPacket {
                pts_ns: (i * 20_000_000) as i64,
                duration_ns: 20_000_000,
                discard_padding_ns: 0,
                config_gen: 1,
                bytes: pkt_buf[..n].to_vec(),
            })
            .expect("push opus packet");
    }
    session.end_audio_input();

    // Wait for worker thread to decode all 5 packets into the voice ring (5 * 960 - 312 = 4488 frames).
    let expected_frames = 5 * 960 - pre_skip as usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = session.audio_clock().expect("audio clock");
        if snap.buffered_frames as usize >= expected_frames {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for decoded opus frames: got {}",
            snap.buffered_frames
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        session.audio_clock().unwrap().buffered_frames as usize,
        expected_frames,
        "exact frame count after pre_skip"
    );

    session.set_playback_state(true, 1.0, false, 1.0);

    // Pull audio through the lock-free mixer in 512-frame callbacks and verify monotonic PTS & energy.
    let mixer = backend.mixer();
    let mut total_energy = 0.0f64;
    let mut prev_pts = i64::MIN;
    let mut left = vec![0.0f32; 512];
    let mut right = vec![0.0f32; 512];
    for step in 0..10u64 {
        mixer.render(48_000.0, 1_000_000 + step * 10_666_667, &mut left, &mut right);
        for (&l, &r) in left.iter().zip(&right) {
            total_energy += f64::from(l * l + r * r);
        }
        let snap = session.audio_clock().unwrap();
        assert!(
            snap.played_pts_ns >= prev_pts,
            "played_pts_ns must be monotonic: {} < {}",
            snap.played_pts_ns,
            prev_pts
        );
        prev_pts = snap.played_pts_ns;
    }

    assert!(total_energy > 10.0, "decoded sine energy should be non-trivial, got {total_energy}");
    let final_snap = session.audio_clock().unwrap();
    assert!(final_snap.drained_eos, "audio EOS should drain after all frames play");
    assert_eq!(final_snap.buffered_frames, 0);
    assert!(final_snap.played_pts_ns >= 90_000_000, "played PTS should reach ~100 ms, got {}", final_snap.played_pts_ns);
    session.close();
}

#[test]
fn media_host_audio_mixer_flush_drops_stale_generation() {
    let backend = HostMediaBackend::new();
    let mixer = backend.mixer();
    let vh = mixer.allocate_voice().expect("voice slot");
    let voice = vh.voice();

    let gen1 = voice.generation();
    voice.set_playback_state(true, 1.0, false, 1.0);

    // Push generation 1 audio with strictly positive +0.6 samples.
    let gen1_samples = vec![0.6f32; 512 * 2];
    assert_eq!(voice.push_interleaved_48k_stereo(gen1, 1_000_000_000, &gen1_samples), 512);

    // Flush to generation 2 at t = 5.0 s!
    let gen2 = gen1 + 1;
    let target_pts = 5_000_000_000i64;
    voice.flush(gen2, target_pts);

    // Push generation 2 audio with strictly negative -0.25 samples.
    let gen2_samples = vec![-0.25f32; 256 * 2];
    assert_eq!(voice.push_interleaved_48k_stereo(gen2, target_pts, &gen2_samples), 256);

    let mut left = vec![0.0f32; 256];
    let mut right = vec![0.0f32; 256];
    mixer.render(48_000.0, 99_000_000, &mut left, &mut right);

    for (i, (&l, &r)) in left.iter().zip(&right).enumerate() {
        assert!(
            (l - (-0.25)).abs() < 1e-5 && (r - (-0.25)).abs() < 1e-5,
            "sample {i} leaked stale gen-1 audio: ({l}, {r})"
        );
    }
    let snap = voice.clock_snapshot();
    assert_eq!(snap.generation, gen2);
    assert!(snap.played_pts_ns >= target_pts);
    assert_eq!(snap.buffered_frames, 0);
}

#[test]
fn media_host_vp8_decodes_raw_webm_packets() {
    let backend = HostMediaBackend::new();
    let supported = backend.capabilities().vp8.supported;
    assert_eq!(supported, makepad_video::vp8_available());
    if !supported { return; }
    let (width, height) = (64, 48);
    let mut encoder = VideoStreamEncoder::new_vp8(VideoStreamEncoderOptions {
        width, height, bitrate_kbps: 800, ..Default::default()
    }).unwrap();
    let nv12 = vec![128; (width * height * 3 / 2) as usize];
    let packets = encoder.push_frame_nv12(&nv12, 0).unwrap();
    assert_eq!(packets.len(), 1);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut session = backend.create_session(VideoHandle(1), Arc::new(move || { let _ = tx.send(()); })).unwrap();
    session.configure_video(VideoCodecConfig {
        codec: VideoCodecKind::Vp8, width, height, bit_depth: 8, orientation: Default::default(),
        color: VideoColorSpace::BT709, extra_data: Vec::new(), nal_length_size: 0,
    }, 1).unwrap();
    for pkt in packets {
        session.push_video(EncodedVideoPacket {
            pts_ns: 33_333_300, dts_ns: 33_333_300, duration_ns: 33_333_300,
            is_keyframe: pkt.is_key, config_gen: 1, bytes: pkt.data,
        }).unwrap();
    }
    session.end_video_input();
    let mut frames = Vec::new();
    while !session.video_eos_reached() {
        rx.recv_timeout(Duration::from_secs(1)).expect("decoder wake");
        session.poll_video_frames(&mut frames).unwrap();
    }
    assert_eq!(frames.len(), 1);
    let picture = &frames[0];
    assert_eq!((picture.width, picture.height, picture.pts_ns), (width, height, 33_333_300));
    assert_eq!(picture.layout, VideoPixelLayout::CpuNv12);
}

#[test]
fn media_host_h264_annexb_decode_and_lease_recycle() {
    if !VideoStreamDecoder::decodes(StreamVideoCodec::H264) {
        return;
    }
    let width = 64u32;
    let height = 48u32;
    let Ok(mut encoder) = VideoStreamEncoder::new(VideoStreamEncoderOptions {
        codec: StreamVideoCodec::H264,
        width,
        height,
        fps: 30,
        bitrate_kbps: 800,
        keyint: 10,
        low_latency: true,
        full_chroma: false,
        constrained_baseline: true,
    }) else {
        // Platform without a stream encoder cannot synthesize H.264 on the fly.
        return;
    };

    let mut nv12 = vec![128u8; (width * height * 3 / 2) as usize];
    let mut packets = Vec::new();
    for i in 0..10i64 {
        nv12[..(width * height) as usize].fill(60 + (i as u8) * 14);
        let pts_100ns = i * 333_333;
        for pkt in encoder.push_frame_nv12(&nv12, pts_100ns).expect("encode h264") {
            packets.push((pkt.data, pkt.pts_100ns * 100, pkt.is_key));
        }
    }
    for pkt in encoder.flush().expect("flush h264") {
        packets.push((pkt.data, pkt.pts_100ns * 100, pkt.is_key));
    }
    assert!(packets.len() >= 10, "expected 10 encoded H.264 packets, got {}", packets.len());

    // 1. Test CPU NV12 path + FrameLease recycling (`allocated_buffers() <= 4`).
    let cpu_backend = HostMediaBackend::with_options(HostMediaOptions {
        prefer_cpu_video: true,
    });
    let mut cpu_session = cpu_backend
        .create_host_session(VideoHandle(10), Arc::new(|| {}))
        .expect("cpu session");
    cpu_session
        .configure_video(
            VideoCodecConfig {
                codec: VideoCodecKind::H264,
                width,
                height,
                bit_depth: 8,
                orientation: Default::default(),
                color: VideoColorSpace::BT709,
                extra_data: Vec::new(),
                nal_length_size: 0,
            },
            1,
        )
        .expect("configure video");

    let mut drained = Vec::new();
    let mut total_cpu_frames = 0usize;
    for (bytes, pts_ns, is_keyframe) in &packets {
        while !cpu_session.wants_video_input() {
            std::thread::sleep(Duration::from_millis(1));
        }
        cpu_session
            .push_video(EncodedVideoPacket {
                pts_ns: *pts_ns,
                dts_ns: *pts_ns,
                duration_ns: 33_333_300,
                is_keyframe: *is_keyframe,
                config_gen: 1,
                bytes: bytes.clone(),
            })
            .expect("push video");
        // Drain & drop leases incrementally so recycled buffers return to VideoStreamDecoder!
        let wait_until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_until {
            drained.clear();
            cpu_session.poll_video_frames(&mut drained).expect("poll");
            if !drained.is_empty() {
                for f in drained.drain(..) {
                    assert_eq!((f.width, f.height), (width, height));
                    assert_eq!(f.layout, VideoPixelLayout::CpuNv12);
                    assert!(matches!(f.backing, VideoFrameBacking::CpuBytes(_)));
                    let (rw, rh, rgba) = f.lease.as_ref().unwrap().read_rgba8().expect("rgba readback");
                    assert_eq!((rw, rh), (width, height));
                    assert_eq!(rgba.len(), (width * height * 4) as usize);
                    total_cpu_frames += 1;
                    // Dropping `f` here drops `backing` then `lease`, recycling the Vec<u8>!
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    cpu_session.end_video_input();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cpu_session.video_eos_reached() && Instant::now() < deadline {
        drained.clear();
        cpu_session.poll_video_frames(&mut drained).expect("poll eos");
        total_cpu_frames += drained.len();
        drained.clear();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(cpu_session.video_eos_reached(), "video EOS should complete");
    assert_eq!(total_cpu_frames, packets.len(), "every encoded frame must decode");
    let allocated = cpu_session.allocated_cpu_buffers();
    assert!(allocated > 0, "the CPU decoder reports the buffers it allocated");
    assert!(
        allocated <= 4,
        "CPU NV12 recycling must keep allocated buffers <= 4, got {allocated}"
    );
    cpu_session.close();

    // 2. Test default GPU zero-copy path (macOS IOSurface -> GpuHandle + RGBA8 readback).
    let gpu_backend = HostMediaBackend::new();
    let mut gpu_session = gpu_backend
        .create_session(VideoHandle(11), Arc::new(|| {}))
        .expect("gpu session");
    gpu_session
        .configure_video(
            VideoCodecConfig {
                codec: VideoCodecKind::H264,
                width,
                height,
                bit_depth: 8,
                orientation: Default::default(),
                color: VideoColorSpace::BT709,
                extra_data: Vec::new(),
                nal_length_size: 0,
            },
            1,
        )
        .expect("configure gpu video");
    for (bytes, pts_ns, is_keyframe) in &packets {
        gpu_session
            .push_video(EncodedVideoPacket {
                pts_ns: *pts_ns,
                dts_ns: *pts_ns,
                duration_ns: 33_333_300,
                is_keyframe: *is_keyframe,
                config_gen: 1,
                bytes: bytes.clone(),
            })
            .expect("push gpu");
    }
    gpu_session.end_video_input();
    let mut gpu_frames = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while (!gpu_session.video_eos_reached() || gpu_frames.len() < packets.len())
        && Instant::now() < deadline
    {
        gpu_session.poll_video_frames(&mut gpu_frames).expect("poll gpu");
        if gpu_session.video_eos_reached() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(gpu_frames.len(), packets.len());
    let last = gpu_frames.last().unwrap();
    if let VideoFrameBacking::GpuHandle { handle, .. } = last.backing {
        assert_ne!(handle, 0, "GPU zero-copy frame must have non-zero handle");
        let (rw, rh, rgba) = last.lease.as_ref().unwrap().read_rgba8().expect("gpu readback");
        assert_eq!((rw, rh), (width, height));
        // Last frame had luma ~186 (bright gray), so RGB should be clearly > 120.
        assert!(rgba[0] > 120, "expected bright luma on last frame, got R={}", rgba[0]);
    }
    gpu_frames.clear();
    let target = 150_000_000;
    let generation = gpu_session.audio_clock().map_or(1, |s| s.generation + 1);
    gpu_session.flush(generation, target);
    let started = Instant::now();
    for (bytes, pts_ns, key) in &packets {
        gpu_session.push_video(EncodedVideoPacket {
            pts_ns: *pts_ns, dts_ns: *pts_ns, duration_ns: 33_333_300,
            is_keyframe: *key, config_gen: 1, bytes: bytes.clone(),
        }).expect("feed seek preroll");
    }
    gpu_session.end_video_input();
    while gpu_frames.is_empty() && started.elapsed() < Duration::from_secs(5) {
        gpu_session.poll_video_frames(&mut gpu_frames).expect("poll seek preview");
        if gpu_frames.is_empty() { std::thread::sleep(Duration::from_millis(1)); }
    }
    let frame = gpu_frames.first().expect("H.264 seek preview");
    assert!(frame.pts_ns <= target && frame.pts_ns + frame.duration_ns > target,
        "the first preview starts at {} ns for {target} ns", frame.pts_ns);
    eprintln!("H.264 seek to {target} ns returned {} ns in {:?}", frame.pts_ns, started.elapsed());
    gpu_session.close();
}

#[test]
fn media_host_audio_clock_sync_resampling_and_native_hw_fence_seam() {
    // 1. Verify resampling from 24 kHz mono to 48 kHz stereo.
    let mut out = Vec::new();
    resample_to_48k_stereo(&[0.0, 0.5, 1.0, 0.5], 24_000, 1, &mut out);
    assert_eq!(out.len(), 8 * 2);
    assert!((out[0] - 0.0).abs() < 1e-5 && (out[1] - 0.0).abs() < 1e-5);
    assert!((out[2] - 0.25).abs() < 1e-5 && (out[3] - 0.25).abs() < 1e-5);

    // 2. Verify mixer rate resampling + multi-voice clipping.
    let backend = HostMediaBackend::new();
    let mixer = backend.mixer();
    let v1 = mixer.allocate_voice().unwrap();
    let v2 = mixer.allocate_voice().unwrap();
    let g1 = v1.voice().generation();
    let g2 = v2.voice().generation();
    v1.voice().set_playback_state(true, 1.0, false, 1.0);
    v2.voice().set_playback_state(true, 1.0, false, 1.0);
    v1.voice()
        .push_interleaved_48k_stereo(g1, 0, &vec![0.8; 512 * 2]);
    v2.voice()
        .push_interleaved_48k_stereo(g2, 0, &vec![0.8; 512 * 2]);
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    // Render at 44.1 kHz output device rate.
    mixer.render(44_100.0, 123_456, &mut l, &mut r);
    assert!(l.iter().all(|&s| (s - 1.0).abs() < 1e-5), "mixed sum clamps cleanly at +1.0");
    assert_eq!(v1.voice().clock_snapshot().host_time_ns, 123_456);
    assert_eq!(MIXER_SAMPLE_RATE, 48_000);

    // 3. Verify MakepadOS NVDEC/RKVDEC fence-tracked lease contract.
    let released_slot = Arc::new(AtomicU64::new(0));
    let released_fence = Arc::new(AtomicU64::new(0));
    let rs = Arc::clone(&released_slot);
    let rf = Arc::clone(&released_fence);
    let lease = FrameLease::new(Arc::new(NativeHwFrameLease::new(7, move |slot, fence| {
        rs.store(slot, Ordering::Release);
        rf.store(fence, Ordering::Release);
    })));
    let surface = make_native_gpu_surface(
        1,
        0,
        16_666_667,
        3840,
        2160,
        VideoColorSpace::BT709,
        NativeSurfaceKind::MakepadOsRk3399Dma32 {
            scanout_capable: true,
        },
        0xDEAD_BEEF,
        false,
        lease,
    );
    assert_eq!(surface.layout, VideoPixelLayout::GpuBiplanarNv12);
    assert!(matches!(
        surface.backing,
        VideoFrameBacking::GpuHandle {
            handle: 0xDEAD_BEEF,
            scanout_capable: true,
            ..
        }
    ));
    surface.lease.as_ref().unwrap().record_gpu_read_fence(42);
    surface.lease.as_ref().unwrap().record_gpu_read_fence(10); // monotonic max!
    drop(surface);
    assert_eq!(released_slot.load(Ordering::Acquire), 7);
    assert_eq!(released_fence.load(Ordering::Acquire), 42);

    // 4. Verify Vorbis Xiph header splitter rejects malformed input cleanly.
    assert!(split_xiph_vorbis_headers(&[]).is_err());
    assert!(split_xiph_vorbis_headers(&[2, 255, 255]).is_err());
    let (h0, h1, h2) = split_xiph_vorbis_headers(&[2, 2, 3, 1, 2, 3, 4, 5, 6, 7]).unwrap();
    assert_eq!((h0, h1, h2), (&[1, 2][..], &[3, 4, 5][..], &[6, 7][..]));
}

#[test]
fn media_host_probes_vp9_av1_and_routes_session() {
    let caps = crate::probe_capabilities();
    assert_eq!(caps.h264.supported, VideoStreamDecoder::decodes(StreamVideoCodec::H264));
    assert_eq!(caps.hevc.supported, VideoStreamDecoder::decodes(StreamVideoCodec::Hevc));
    assert_eq!(caps.vp9.supported, VideoStreamDecoder::decodes(StreamVideoCodec::Vp9));
    assert_eq!(caps.av1.supported, VideoStreamDecoder::decodes(StreamVideoCodec::Av1));
    for (cap, codec) in [
        (&caps.h264, StreamVideoCodec::H264), (&caps.hevc, StreamVideoCodec::Hevc),
        (&caps.vp9, StreamVideoCodec::Vp9), (&caps.av1, StreamVideoCodec::Av1),
    ] {
        assert_eq!(cap.hardware, cap.supported && VideoStreamDecoder::decodes_hardware(codec));
        assert_eq!(cap.ten_bit, cap.supported && VideoStreamDecoder::decodes_p010(codec));
    }
    if caps.vp9.supported {
        assert_eq!((caps.vp9.max_width, caps.vp9.max_height), (4096, 2160));
    }
    if caps.av1.supported {
        assert_eq!((caps.av1.max_width, caps.av1.max_height), (4096, 2160));
    }

    let backend = HostMediaBackend::with_options(HostMediaOptions {
        prefer_cpu_video: true,
    });
    let mut session = backend
        .create_host_session(VideoHandle(42), Arc::new(|| {}))
        .expect("create host session");

    for (gen_idx, (kind, stream_codec)) in [
        (VideoCodecKind::H264, StreamVideoCodec::H264),
        (VideoCodecKind::Vp9, StreamVideoCodec::Vp9),
        (VideoCodecKind::Av1, StreamVideoCodec::Av1),
    ]
    .into_iter()
    .enumerate()
    {
        let res = session.configure_video(
            VideoCodecConfig {
                codec: kind,
                width: 64,
                height: 64,
                bit_depth: 8,
                orientation: Default::default(),
                color: VideoColorSpace::BT709,
                extra_data: Vec::new(),
                nal_length_size: 0,
            },
            (gen_idx + 1) as u32,
        );
        if VideoStreamDecoder::decodes(stream_codec) {
            assert!(
                res.is_ok(),
                "HostDecoderSession must accept ConfigureVideo for supported {kind:?}: {res:?}"
            );
        } else {
            assert!(
                matches!(res, Err(makepad_web_types::media::MediaDecodeError::UnsupportedCodec(_))),
                "unsupported {kind:?} should report UnsupportedCodec cleanly, got {res:?}"
            );
        }
    }
    session.close();
}

/// A WebAudio stand-in: adds a constant to both channels and counts its renders.
struct ConstSource {
    value: f32,
    renders: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
}

impl AudioRenderSource for ConstSource {
    fn render_add(&mut self, _rate: u32, _t: u64, left: &mut [f32], right: &mut [f32]) -> bool {
        if !left.is_empty() {
            self.renders.fetch_add(1, Ordering::Relaxed);
        }
        left.iter_mut().chain(right.iter_mut()).for_each(|s| *s += self.value);
        true
    }
}

impl Drop for ConstSource {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

struct RecordingTap(UiCell<(usize, f64)>);

impl MediaAudioTap for RecordingTap {
    fn push_48k_stereo(&self, left: &[f32], right: &[f32]) {
        self.0.with(|g| {
            g.0 += left.len();
            g.1 += left.iter().zip(right).map(|(l, r)| f64::from(l * l + r * r)).sum::<f64>();
        });
    }
}

/// Records what the echo canceller's render tap is handed: the rate, the frames and the last sample.
struct AecTapRec(UiCell<(f64, usize, f32)>);

impl AecRenderTap for AecTapRec {
    fn push_render_stereo(&self, sample_rate: f64, left: &[f32], _right: &[f32]) {
        self.0.with(|g| {
            (g.0, g.1) = (sample_rate, g.1 + left.len());
            g.2 = left.last().copied().unwrap_or(0.0);
        });
    }
}

#[test]
fn media_host_mixes_video_audio_and_webaudio_concurrently() {
    let backend = HostMediaBackend::new();
    let mut session = backend.create_session(VideoHandle(9), Arc::new(|| {})).expect("create session");
    let config = AudioCodecConfig {
        codec: AudioCodecKind::Opus, sample_rate: 48_000, channels: 2, pre_skip_frames: 312,
        output_gain_q8: 0, extra_data: Vec::new(),
    };
    session.configure_audio(config, 1).expect("configure opus");
    let mut enc = Encoder::new(EncoderConfig {
        channels: OpusChannels::Stereo, bandwidth: Bandwidth::Full, frame: FrameSize::Ms20, bitrate: 96_000,
    });
    let (mut pkt_buf, mut phase) = ([0u8; 1276], 0.0f32);
    for i in 0..8u64 {
        let mut pcm = vec![0.0f32; 960 * 2];
        for f in 0..960 {
            let s = (phase * std::f32::consts::TAU).sin() * 0.3;
            (pcm[f * 2], pcm[f * 2 + 1]) = (s, -s);
            phase += 440.0 / 48_000.0;
        }
        let n = enc.encode(&pcm, &mut pkt_buf);
        let pkt = EncodedAudioPacket {
            pts_ns: (i * 20_000_000) as i64, duration_ns: 20_000_000, discard_padding_ns: 0, config_gen: 1,
            bytes: pkt_buf[..n].to_vec(),
        };
        session.push_audio(pkt).expect("push opus packet");
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while (session.audio_clock().unwrap().buffered_frames as usize) < 8 * 960 - 312 {
        assert!(Instant::now() < deadline, "timed out waiting for decoded opus frames");
        std::thread::sleep(Duration::from_millis(2));
    }
    session.set_playback_state(true, 1.0, false, 1.0);

    let (renders, dropped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let source = ConstSource { value: 0.25, renders: Arc::clone(&renders), dropped: Arc::clone(&dropped) };
    let mut handle = backend.attach_audio_render(Box::new(source)).expect("webaudio slot");
    let mixer = backend.mixer();
    assert_eq!(mixer.active_webaudio_slots(), 1);

    // Both signals: the WebAudio DC offset and the decoded sine around it.
    let (mut left, mut right) = (vec![0.0f32; 512], vec![0.0f32; 512]);
    mixer.render(48_000.0, 1, &mut left, &mut right);
    let mean = left.iter().sum::<f32>() / 512.0;
    let sine_energy: f32 = left.iter().map(|s| (s - 0.25) * (s - 0.25)).sum();
    assert!((mean - 0.25).abs() < 0.1, "webaudio DC missing from the mix: mean {mean}");
    assert!(sine_energy > 1.0, "media voice missing from the mix: energy {sine_energy}");
    assert_eq!(renders.load(Ordering::Relaxed), 1);

    // Out-of-range and NaN WebAudio output is clamped and sanitized.
    let nan = ConstSource { value: f32::NAN, renders: Arc::new(AtomicUsize::new(0)), dropped: Arc::clone(&dropped) };
    let loud_handle = backend.attach_audio_render(Box::new(nan)).expect("second webaudio slot");
    mixer.render(48_000.0, 2, &mut left, &mut right);
    assert!(left.iter().chain(&right).all(|s| s.is_finite() && (-1.0..=1.0).contains(s)), "mix not sanitized");
    drop(loud_handle);
    assert_eq!(dropped.load(Ordering::Relaxed), 1, "a released source drops on the releasing thread");

    // A muted slot does not render at all.
    handle.set_muted(true);
    mixer.render(48_000.0, 3, &mut left, &mut right);
    assert_eq!(renders.load(Ordering::Relaxed), 2, "a muted slot must not run its DSP");
    handle.set_muted(false);

    // Tapping diverts the voice: the speakers get only WebAudio, the tap gets 48 kHz frames.
    let tap = Arc::new(RecordingTap(UiCell::new((0, 0.0))));
    session.set_audio_tap(Some(tap.clone() as Arc<dyn MediaAudioTap>));
    let (mut l441, mut r441) = (vec![0.0f32; 441], vec![0.0f32; 441]);
    mixer.render(44_100.0, 4, &mut l441, &mut r441);
    assert!(l441.iter().chain(&r441).all(|&s| (s - 0.25).abs() < 1e-6), "tapped voice leaked to the speakers");
    let (frames, energy) = tap.0.with(|g| *g);
    assert_eq!(frames, 480, "the tap receives 48 kHz frames whatever the device rate");
    assert!(energy > 1.0, "the tap received silence: {energy}");

    // The echo canceller's render tap hears the final mix at the device rate, and nothing once off.
    let aec = Arc::new(AecTapRec(UiCell::new((0.0, 0, 0.0))));
    mixer.set_aec_render_tap(Some(aec.clone() as Arc<dyn AecRenderTap>));
    mixer.render(44_100.0, 5, &mut l441, &mut r441);
    mixer.set_aec_render_tap(None);
    mixer.render(44_100.0, 6, &mut l441, &mut r441);
    let (rate, frames, last) = aec.0.with(|g| *g);
    assert_eq!((rate, frames), (44_100.0, 441), "one block at the device rate while tapped, none after");
    assert!((last - 0.25).abs() < 1e-6, "the render tap gets the speakers' mix: {last}");
    session.set_audio_tap(None);

    handle.close();
    assert_eq!(mixer.active_webaudio_slots(), 0);
    assert_eq!(dropped.load(Ordering::Relaxed), 2);
    mixer.render(48_000.0, 7, &mut left, &mut right);
    assert_eq!(renders.load(Ordering::Relaxed), 5, "a closed slot stops rendering");
    session.close();
}

#[test]
fn media_host_decodes_a_whole_wav_file_packet_by_its_header() {
    // 80 mono frames of 16-bit PCM at 8 kHz: 10 ms.
    let pcm: Vec<u8> = (0..80).flat_map(|_| 8192i16.to_le_bytes()).collect();
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    for word in [16u32, 0x0001_0001, 8_000, 16_000, 0x0010_0002] {
        wav.extend_from_slice(&word.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    let config = AudioCodecConfig {
        codec: AudioCodecKind::Pcm,
        sample_rate: 48_000,
        channels: 2,
        pre_skip_frames: 0,
        output_gain_q8: 0,
        extra_data: Vec::new(),
    };
    let mut decoder = HostAudioDecoder::open(&config, Default::default()).expect("pcm decoder");
    let mut out = Vec::new();
    let packet = EncodedAudioPacket { pts_ns: 0, duration_ns: 10_000_000, discard_padding_ns: 0, config_gen: 1, bytes: wav };
    decoder.decode_packet(&packet, &mut out).expect("decode wav");
    assert!((478..=482).contains(&(out.len() / 2)), "10 ms at 48 kHz, got {} frames", out.len() / 2);
    assert!((out[480] - 0.25).abs() < 0.01 && (out[481] - 0.25).abs() < 0.01);

    // A progressive stream supplies fmt once. Split samples across an
    // uneven packet boundary without resetting the resampling phase.
    let config = AudioCodecConfig {
        sample_rate: 8_000, channels: 1, extra_data: packet.bytes[20..36].to_vec(), ..config
    };
    let mut decoder = HostAudioDecoder::open(&config, Default::default()).unwrap();
    let mut streamed = Vec::new();
    let mut block = Vec::new();
    for (i, bytes) in pcm.chunks(62).enumerate() {
        let pts_ns = (i * 31 * 125_000) as i64;
        let packet = EncodedAudioPacket {
            pts_ns, duration_ns: bytes.len() as i64 / 2 * 125_000, bytes: bytes.to_vec(), ..packet
        };
        assert_eq!(decoder.decode_packet(&packet, &mut block).unwrap(), pts_ns);
        streamed.extend_from_slice(&block);
    }
    decoder.flush(&mut block).unwrap();
    streamed.extend(block);
    assert_eq!(streamed, out);
}

/// One MP4 `fLaC` sample decodes behind the stream header of its track.
#[test]
fn media_host_decodes_a_flac_frame_on_its_own() {
    let crc = |bytes: &[u8], width: u32, poly: u32| bytes.iter().fold(0u32, |crc, &byte| {
        (0..8).fold(crc ^ (u32::from(byte) << (width - 8)), |crc, _| {
            let shifted = (crc << 1) & ((1 << width) - 1);
            if crc >> (width - 1) == 1 { shifted ^ poly } else { shifted }
        })
    });
    // STREAMINFO: 4096 sample blocks, 48 kHz, stereo, 16 bits, length unknown.
    let mut header = b"fLaC\x80\0\0\x22\x10\0\x10\0\0\0\0\0\0\0".to_vec();
    header.extend_from_slice(&((48_000u32 << 12) | (1 << 9) | (15 << 4)).to_be_bytes());
    header.resize(42, 0);
    // Frame number 5: two constant subframes of 4096 samples.
    let mut frame = vec![0xFF, 0xF8, 0xC0, 0x10, 5];
    frame.push(crc(&frame, 8, 0x07) as u8);
    frame.extend_from_slice(&[0, 0x20, 0, 0, 0xE0, 0]);
    frame.extend_from_slice(&(crc(&frame, 16, 0x8005) as u16).to_be_bytes());

    let config = AudioCodecConfig {
        codec: AudioCodecKind::Flac, sample_rate: 48_000, channels: 2, pre_skip_frames: 0,
        output_gain_q8: 0, extra_data: header,
    };
    let mut decoder = HostAudioDecoder::open(&config, Default::default()).expect("flac decoder");
    let mut out = Vec::new();
    let packet = EncodedAudioPacket { pts_ns: 7, duration_ns: 85_333_333, discard_padding_ns: 0, config_gen: 1, bytes: frame };
    assert_eq!(decoder.decode_packet(&packet, &mut out).expect("decode flac"), 7);
    assert_eq!(out.len(), 4096 * 2);
    assert!((out[0] - 0.25).abs() < 0.001 && (out[1] + 0.25).abs() < 0.001);
}

#[test]
fn media_host_joins_packets_at_other_rates_without_a_seam() {
    // A 1 kHz tone, whole and in packets of uneven sizes.
    for rate in [8_000u32, 22_050, 44_100, 96_000] {
        let tone: Vec<f32> = (0..rate / 2)
            .flat_map(|i| {
                let s = (i as f32 * 1000.0 / rate as f32 * std::f32::consts::TAU).sin() * 0.5;
                [s, -s]
            })
            .collect();
        let mut whole = Vec::new();
        resample_to_48k_stereo(&tone, rate, 2, &mut whole);
        assert_eq!(whole.len(), 24_000 * 2, "half a second of {rate} Hz");
        let (mut resampler, mut joined, mut at) = (StereoResampler::default(), Vec::new(), 0);
        for size in [1, 2, 1023, 1024, 7].into_iter().cycle() {
            let end = (at + size * 2).min(tone.len());
            resampler.push(&tone[at..end], rate, 2, ChannelOrder::Wave, &mut joined);
            at = end;
            if at == tone.len() { break; }
        }
        resampler.finish(&mut joined);
        assert!(whole == joined, "{rate} Hz: packets changed the signal");
        // Neighbouring samples of the tone never differ by more than this; a seam would.
        let step = joined.chunks_exact(2).zip(joined[2..].chunks_exact(2)).map(|(a, b)| (a[0] - b[0]).abs()).fold(0.0, f32::max);
        assert!(step < 0.5 * std::f32::consts::TAU * 1000.0 / 48_000.0 * 1.05, "{rate} Hz: jump of {step}");
    }
}

#[test]
fn media_host_folds_surround_channels_into_stereo() {
    const G: f32 = std::f32::consts::FRAC_1_SQRT_2;
    // The speakers of each layout, in the order its decoder gives them.
    let layouts: [(ChannelOrder, &str); 14] = [
        (ChannelOrder::Wave, "M"),
        (ChannelOrder::Wave, "L R"),
        (ChannelOrder::Wave, "L R C"),
        (ChannelOrder::Wave, "L R SL SR"),
        (ChannelOrder::Aac, "L R C B"),
        (ChannelOrder::Wave, "L R C SL SR"),
        (ChannelOrder::Aac, "L R C LFE SL SR"),
        (ChannelOrder::Wave, "L R C LFE B SL SR"),
        (ChannelOrder::Wave, "L R C LFE SL SR SL SR"),
        (ChannelOrder::Vorbis, "L C R"),
        (ChannelOrder::Vorbis, "L C R SL SR"),
        (ChannelOrder::Vorbis, "L C R SL SR LFE"),
        (ChannelOrder::Vorbis, "L C R SL SR B LFE"),
        (ChannelOrder::Vorbis, "L C R SL SR SL SR LFE"),
    ];
    for (order, speakers) in layouts {
        let count = speakers.split(' ').count();
        for (channel, speaker) in speakers.split(' ').enumerate() {
            let mut frame = vec![0.0f32; count];
            frame[channel] = 1.0;
            let mut out = Vec::new();
            StereoResampler::default().push(&frame, 48_000, count as u16, order, &mut out);
            let expected = match speaker {
                "M" => [1.0, 1.0],
                "L" => [1.0, 0.0],
                "R" => [0.0, 1.0],
                "C" => [G, G],
                "SL" => [G, 0.0],
                "SR" => [0.0, G],
                "B" => [0.5, 0.5],
                _ => [0.0, 0.0],
            };
            assert_eq!(out, expected, "{speaker} of {speakers}");
        }
    }
    // Channels past the eighth keep the frames apart and are not heard.
    let mut out = Vec::new();
    let frame = |l: f32, rest: f32| [l, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, rest, rest];
    resample_to_48k_stereo(&[frame(0.25, 1.0), frame(0.5, 1.0)].concat(), 48_000, 10, &mut out);
    assert_eq!(out, [0.25, 0.0, 0.5, 0.0]);
}

#[test]
fn media_host_trims_opus_delay_only_at_the_start_of_the_stream() {
    let mut encoder = Encoder::new(EncoderConfig {
        channels: OpusChannels::Stereo, bandwidth: Bandwidth::Full, frame: FrameSize::Ms20, bitrate: 96_000,
    });
    let mut bytes = [0u8; 1276];
    let len = encoder.encode(&[0.1; 960 * 2], &mut bytes);
    let packet = |pts_ns: i64, discard_padding_ns: i64| EncodedAudioPacket {
        pts_ns, duration_ns: 20_000_000, discard_padding_ns, config_gen: 1, bytes: bytes[..len].to_vec(),
    };
    let config = AudioCodecConfig {
        codec: AudioCodecKind::Opus, sample_rate: 48_000, channels: 2, pre_skip_frames: 1200, output_gain_q8: 0,
        extra_data: b"OpusHead\x01\x02\xb0\x04\x80\xbb\0\0\0\0\0".to_vec(),
    };
    let mut decoder = HostAudioDecoder::open(&config, Default::default()).expect("opus decoder");
    let mut out = Vec::new();
    let mut decode = |decoder: &mut HostAudioDecoder, pkt: EncodedAudioPacket| {
        let pts_ns = decoder.decode_packet(&pkt, &mut out).expect("decode opus");
        (pts_ns, out.len() / 2)
    };
    // The delay is longer than a packet: the first is dropped whole.
    for _ in 0..2 {
        assert_eq!(decode(&mut decoder, packet(0, 0)), (20_000_000, 0));
        assert_eq!(decode(&mut decoder, packet(20_000_000, 0)), (25_000_000, 720));
        assert_eq!(decode(&mut decoder, packet(40_000_000, 0)), (40_000_000, 960));
        // A seek into the stream drops nothing. Back at its start, as a loop does, the delay is there again.
        decoder.reset();
        assert_eq!(decode(&mut decoder, packet(60_000_000, 0)), (60_000_000, 960));
        decoder.reset();
    }
    // Padding is cut from the end, or with a negative duration from the start.
    decoder.reset();
    assert_eq!(decode(&mut decoder, packet(60_000_000, 5_000_000)), (60_000_000, 720));
    assert_eq!(decode(&mut decoder, packet(80_000_000, -5_000_000)), (85_000_000, 720));
    assert_eq!(decode(&mut decoder, packet(100_000_000, i64::MAX)), (100_000_000, 0));
    assert_eq!(decode(&mut decoder, packet(120_000_000, i64::MIN)), (140_000_000, 0));
    // Damage is an error for that packet alone.
    let damaged = EncodedAudioPacket { bytes: Vec::new(), ..packet(140_000_000, 0) };
    assert!(decoder.decode_packet(&damaged, &mut Vec::new()).is_err());
    assert_eq!(decode(&mut decoder, packet(160_000_000, 0)), (160_000_000, 960));
}

#[test]
fn media_host_mixer_holds_unplayable_rates_and_returns_to_whole_frames() {
    let backend = HostMediaBackend::new();
    let mixer = backend.mixer();
    let handle = mixer.allocate_voice().unwrap();
    let voice = handle.voice();
    let ramp: Vec<f32> = (0..1000).flat_map(|i| [i as f32 / 1024.0, 0.0]).collect();
    assert_eq!(voice.push_interleaved_48k_stereo(voice.generation(), 0, &ramp), 1000);
    let render = |frames: usize| {
        let (mut left, mut right) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        mixer.render(48_000.0, 1, &mut left, &mut right);
        left
    };
    for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        voice.set_playback_state(true, 1.0, false, rate);
        assert!(!voice.is_playing());
        assert_eq!(render(16), [0.0; 16], "rate {rate}");
        assert_eq!(voice.buffered_frames(), 1000, "rate {rate} holds the position");
    }
    // Rates out of range are limited, and the clock stays on the media timeline.
    voice.set_playback_state(true, 1.0, false, 100.0);
    render(10);
    assert_eq!(voice.buffered_frames(), 1000 - 160);
    assert_eq!(voice.clock_snapshot().played_pts_ns, 144 * 1_000_000_000 / 48_000);
    // 1.5 for an odd number of frames ends between two frames; at 1.0 the samples are exact again.
    voice.set_playback_state(true, 1.0, false, 1.5);
    render(5);
    voice.set_playback_state(true, 1.0, false, 1.0);
    let first = 1000 - voice.buffered_frames() as usize;
    assert_eq!(render(8), (first..first + 8).map(|i| i as f32 / 1024.0).collect::<Vec<_>>());
    // Volume out of range is limited, and one that is not a number is silence.
    for (volume, muted, gain) in [(2.0, false, 1.0), (0.5, false, 0.5), (-1.0, false, 0.0), (f32::NAN, false, 0.0), (1.0, true, 0.0)] {
        voice.set_playback_state(true, volume, muted, 1.0);
        let at = 1000 - voice.buffered_frames() as usize;
        assert_eq!(render(1), [at as f32 / 1024.0 * gain], "volume {volume}, muted {muted}");
    }
}

#[test]
fn media_host_clock_stays_with_its_generation_while_audio_plays() {
    let backend = HostMediaBackend::new();
    let mixer = Arc::clone(backend.mixer());
    let handle = mixer.allocate_voice().unwrap();
    let voice = handle.voice();
    voice.set_playback_state(true, 1.0, false, 1.0);
    let (mut left, mut right) = ([0.0f32; 64], [0.0f32; 64]);

    // The end is reached once everything played, and withdrawn by more frames or a seek.
    let generation = voice.generation();
    voice.push_interleaved_48k_stereo(generation, 0, &[0.1; 100 * 2]);
    voice.mark_eos(generation);
    mixer.render(48_000.0, 1, &mut left, &mut right);
    assert!(!voice.clock_snapshot().drained_eos);
    mixer.render(48_000.0, 2, &mut left, &mut right);
    assert!(voice.clock_snapshot().drained_eos);
    voice.push_interleaved_48k_stereo(generation, 0, &[0.1; 10 * 2]);
    assert!(!voice.clock_snapshot().drained_eos);
    mixer.render(48_000.0, 3, &mut left, &mut right);
    assert!(!voice.clock_snapshot().drained_eos, "played out, but not the end");
    voice.mark_eos(generation);
    assert!(voice.clock_snapshot().drained_eos);

    // Seeks backwards while the audio thread plays: no snapshot shows the time or the end from
    // before the seek under the new generation.
    let stop = Arc::new(AtomicUsize::new(0));
    let audio = std::thread::spawn({
        let (mixer, stop) = (Arc::clone(&mixer), Arc::clone(&stop));
        move || {
            let (mut left, mut right) = ([0.0f32; 16], [0.0f32; 16]);
            while stop.load(Ordering::Relaxed) == 0 {
                mixer.render(48_000.0, 4, &mut left, &mut right);
            }
        }
    });
    for step in 1..=3000u64 {
        let (seek, target) = (generation + step, (4000 - step as i64) * 1_000_000_000);
        voice.flush(seek, target);
        for _ in 0..4 {
            let clock = voice.clock_snapshot();
            assert_eq!((clock.generation, clock.played_pts_ns, clock.drained_eos), (seek, target, false));
        }
        voice.push_interleaved_48k_stereo(seek, target, &[0.1; 32 * 2]);
        voice.mark_eos(seek);
        let clock = voice.clock_snapshot();
        assert!((target..target + 1_000_000).contains(&clock.played_pts_ns), "{clock:?} after a seek to {target}");
    }
    stop.store(1, Ordering::Relaxed);
    audio.join().unwrap();
}

#[test]
fn media_host_decodes_a_whole_ogg_file_at_its_end() {
    // `OpusHead` for stereo with a delay of 312 frames and an output gain of -6.02 dB.
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\xfb\xf9\0";
    let file = |first_granule: u64, last_granule: u64| {
        let mut encoder = Encoder::new(EncoderConfig {
            channels: OpusChannels::Stereo, bandwidth: Bandwidth::Full, frame: FrameSize::Ms20, bitrate: 96_000,
        });
        let (mut file, mut sequence, mut bytes) = (Vec::new(), 0, [0u8; 1276]);
        append_ogg_packet(&mut file, head, 0x02, 0, &mut sequence);
        append_ogg_packet(&mut file, b"OpusTags\0\0\0\0\0\0\0\0", 0, 0, &mut sequence);
        for i in 0..10u64 {
            let pcm: Vec<f32> = (0..960u64).flat_map(|f| {
                let s = ((i * 960 + f) as f32 * 440.0 / 48_000.0 * std::f32::consts::TAU).sin() * 0.5;
                [s, s]
            }).collect();
            let len = encoder.encode(&pcm, &mut bytes);
            let (flags, granule) = if i == 9 { (0x04, last_granule) } else { (0, first_granule + (i + 1) * 960) };
            append_ogg_packet(&mut file, &bytes[..len], flags, granule, &mut sequence);
        }
        file
    };
    let config = AudioCodecConfig {
        codec: AudioCodecKind::Vorbis, sample_rate: 48_000, channels: 2, pre_skip_frames: 0, output_gain_q8: 0, extra_data: Vec::new(),
    };
    let packet = |bytes: Vec<u8>| EncodedAudioPacket { pts_ns: 0, duration_ns: 200_000_000, discard_padding_ns: 0, config_gen: 1, bytes };
    let mut decoder = HostAudioDecoder::open(&config, Default::default()).expect("a file needs no setup headers");
    let mut out = Vec::new();
    // The last page cuts the stream short. Positions that do not start at zero mean a stream joined midway.
    for (first, last, frames) in [(0, 9600, 9600 - 312), (0, 9000, 9000 - 312), (500_000, 509_000, 9000 - 312)] {
        decoder.decode_packet(&packet(file(first, last)), &mut out).expect("queue the file");
        assert!(out.is_empty());
        assert_eq!(decoder.flush(&mut out).expect("decode the file"), Some(0));
        assert_eq!(out.len(), frames * 2, "from {first} to {last}");
        let peak = out[2000..].iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
        assert!((0.2..0.3).contains(&peak), "a tone of 0.5 at half the volume, got {peak}");
        decoder.reset();
    }
    decoder.decode_packet(&packet(b"OggS but no page".to_vec()), &mut out).expect("queue the file");
    assert!(decoder.flush(&mut out).is_err());

    // A Vorbis file, whole and as the packets WebM holds, whose headers are laced into one block.
    let vorbis = include_bytes!("../../../audio_decode/testdata/button-press.ogg");
    let mut whole = Vec::new();
    decoder.decode_packet(&packet(vorbis.to_vec()), &mut whole).expect("queue the file");
    decoder.flush(&mut whole).expect("decode the file");
    let seconds = makepad_audio_decode::probe_duration(vorbis).unwrap();
    assert_eq!(whole.len() / 2, (seconds * 48_000.0).round() as usize);
    let (mut reader, mut packets) = (makepad_audio_decode::ogg::PacketReader::new(vorbis), Vec::new());
    while let Some(p) = reader.next_packet().unwrap() { packets.push(p.data.to_vec()); }
    let lace = |len: usize| [vec![255; len / 255], vec![(len % 255) as u8]].concat();
    let headers = [vec![2], lace(packets[0].len()), lace(packets[1].len()), packets[..3].concat()].concat();
    let mut decoder = HostAudioDecoder::open(&AudioCodecConfig { extra_data: headers, ..config }, Default::default()).expect("headers");
    let (mut joined, mut out) = (Vec::new(), Vec::new());
    for bytes in packets.drain(3..) {
        decoder.decode_packet(&packet(bytes), &mut out).expect("decode a packet");
        joined.extend_from_slice(&out);
    }
    decoder.flush(&mut out).expect("end the packets");
    joined.extend_from_slice(&out);
    // Only the file says how many of its frames count. A file of one page may lose the rest at either end.
    let cut = joined.len().checked_sub(whole.len()).expect("the packets hold the whole file");
    let worst = |from: usize| joined[from..].iter().zip(&whole).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
    let worst = worst(0).min(worst(cut));
    assert!(worst < 1e-5 && whole.iter().any(|s| s.abs() > 0.05), "packets and file differ by {worst}");
}

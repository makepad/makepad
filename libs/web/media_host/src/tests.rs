#![forbid(unsafe_code)]

use crate::audio_dec::{resample_to_48k_stereo, split_xiph_vorbis_headers};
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
use std::sync::{Arc, Mutex};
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

    // 2. Verify mixer rate resampling + multi-voice soft clipping.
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

#[derive(Default)]
struct RecordingTap(Mutex<(usize, f64)>);

impl MediaAudioTap for RecordingTap {
    fn push_48k_stereo(&self, left: &[f32], right: &[f32]) {
        let mut g = self.0.lock().unwrap();
        g.0 += left.len();
        g.1 += left.iter().zip(right).map(|(l, r)| f64::from(l * l + r * r)).sum::<f64>();
    }
}

/// Records what the echo canceller's render tap is handed: the rate, the frames and the last sample.
#[derive(Default)]
struct AecTapRec(Mutex<(f64, usize, f32)>);

impl AecRenderTap for AecTapRec {
    fn push_render_stereo(&self, sample_rate: f64, left: &[f32], _right: &[f32]) {
        let mut g = self.0.lock().unwrap();
        (g.0, g.1) = (sample_rate, g.1 + left.len());
        g.2 = left.last().copied().unwrap_or(0.0);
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
    let tap = Arc::new(RecordingTap::default());
    session.set_audio_tap(Some(tap.clone() as Arc<dyn MediaAudioTap>));
    let (mut l441, mut r441) = (vec![0.0f32; 441], vec![0.0f32; 441]);
    mixer.render(44_100.0, 4, &mut l441, &mut r441);
    assert!(l441.iter().chain(&r441).all(|&s| (s - 0.25).abs() < 1e-6), "tapped voice leaked to the speakers");
    let (frames, energy) = *tap.0.lock().unwrap();
    assert_eq!(frames, 480, "the tap receives 48 kHz frames whatever the device rate");
    assert!(energy > 1.0, "the tap received silence: {energy}");

    // The echo canceller's render tap hears the final mix at the device rate, and nothing once off.
    let aec = Arc::new(AecTapRec::default());
    mixer.set_aec_render_tap(Some(aec.clone() as Arc<dyn AecRenderTap>));
    mixer.render(44_100.0, 5, &mut l441, &mut r441);
    mixer.set_aec_render_tap(None);
    mixer.render(44_100.0, 6, &mut l441, &mut r441);
    let (rate, frames, last) = *aec.0.lock().unwrap();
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

//! Headless WebRTC loopback integration tests, resource-limit / RAII teardown tests,
//! and hostile corrupt-packet zero-panic security regression suite.

mod common;

use makepad_web_rtc::{
    rtp_capabilities,
    yuv::{make_cpu_nv12_surface, synthetic_nv12},
    DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState, LiveAudioTrackSource,
    LiveVideoTrackSource, MediaStream, MediaStreamTrack, PeerConnectionState, RtcConfiguration, RtcEngine,
    RtcError, RtcEvent, RtcPeerConnection, RtcStatEntry, SdpType, SessionDescription,
    SignalingState, ToneChange, TrackCapabilities, TrackId, TrackKind, TrackReadyState, TransceiverDirection,
};
use makepad_web_types::{
    media::{VideoFrameBacking, VideoPixelLayout},
    rtc::{
        ActiveCaptureState, AudioCaptureHandle, AudioCaptureParams, CapturedAudioChunk,
        CapturedVideoFrame, LiveAudioOutputSink, MediaDeviceHost, MediaDeviceKind,
        MediaDevicePolicy, PermissionScope, RawMediaDeviceInfo, RtcPolicyConfig,
        VideoCaptureHandle, VideoCaptureParams,
    },
};
use makepad_webrtc::{
    dtls12::{Client as DtlsClient, DtlsServer, ServerIdentity},
    ice_full::{IceCandidate, IceFull, IceRole, IceSecurityPolicy},
    mdns,
    rtp_mux::RtpMux,
    sctp::{dcep, pr_sctp, Sctp},
    sdp_jsep,
    srtp::SrtpKeys,
    turn::TurnClient,
};
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

fn pump_pair(
    a: &mut RtcPeerConnection,
    b: &mut RtcPeerConnection,
    ev_a: &mut Vec<RtcEvent>,
    ev_b: &mut Vec<RtcEvent>,
) {
    let ea = a.poll_events();
    for ev in &ea {
        if let RtcEvent::IceCandidate(Some(cand)) = ev {
            let _ = b.add_ice_candidate(cand.clone());
        } else if let RtcEvent::IceCandidate(None) = ev {
            let _ = b.add_ice_candidate(makepad_web_rtc::IceCandidateInit {
                candidate: String::new(),
                sdp_mid: None,
                sdp_mline_index: None,
                username_fragment: None,
            });
        }
    }
    ev_a.extend(ea);

    let eb = b.poll_events();
    for ev in &eb {
        if let RtcEvent::IceCandidate(Some(cand)) = ev {
            let _ = a.add_ice_candidate(cand.clone());
        } else if let RtcEvent::IceCandidate(None) = ev {
            let _ = a.add_ice_candidate(makepad_web_rtc::IceCandidateInit {
                candidate: String::new(),
                sdp_mid: None,
                sdp_mline_index: None,
                username_fragment: None,
            });
        }
    }
    ev_b.extend(eb);
}

fn negotiate(a: &mut RtcPeerConnection, b: &mut RtcPeerConnection) {
    let offer = a.create_offer().expect("createOffer");
    a.set_local_description(offer.clone()).expect("A setLocal(offer)");
    b.set_remote_description(offer).expect("B setRemote(offer)");
    let answer = b.create_answer().expect("createAnswer");
    b.set_local_description(answer.clone()).expect("B setLocal(answer)");
    a.set_remote_description(answer).expect("A setRemote(answer)");
    assert_eq!(a.signaling_state(), SignalingState::Stable);
    assert_eq!(b.signaling_state(), SignalingState::Stable);
}

#[test]
fn rtc_loopback_datachannel_and_buffered_amount_low() {
    let policy = RtcPolicyConfig::for_loopback_tests();
    let mut a =
        RtcPeerConnection::new("http://localhost:8080", RtcConfiguration::default(), policy.clone(), true)
            .expect("peer A");
    let mut b =
        RtcPeerConnection::new("http://localhost:8080", RtcConfiguration::default(), policy, true)
            .expect("peer B");

    let dc_a = a
        .create_data_channel("chat", DataChannelInit::default())
        .expect("createDataChannel");

    // Verify JSEP rollback works cleanly before actual negotiation.
    let tmp_offer = a.create_offer().unwrap();
    a.set_local_description(tmp_offer).unwrap();
    assert_eq!(a.signaling_state(), SignalingState::HaveLocalOffer);
    a.set_local_description(SessionDescription {
        sdp_type: SdpType::Rollback,
        sdp: String::new(),
    })
    .unwrap();
    assert_eq!(a.signaling_state(), SignalingState::Stable);

    negotiate(&mut a, &mut b);

    let mut ev_a = Vec::new();
    let mut ev_b = Vec::new();
    let mut dc_b: Option<DataChannelId> = None;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        pump_pair(&mut a, &mut b, &mut ev_a, &mut ev_b);
        for ev in &ev_b {
            if let RtcEvent::DataChannelOpened { id, label, .. } = ev {
                assert_eq!(label, "chat");
                dc_b = Some(*id);
            }
        }
        if a.connection_state() == PeerConnectionState::Connected
            && b.connection_state() == PeerConnectionState::Connected
            && a.data_channel_state(dc_a) == Some(DataChannelState::Open)
            && dc_b.is_some()
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(a.connection_state(), PeerConnectionState::Connected, "A connected");
    assert_eq!(b.connection_state(), PeerConnectionState::Connected, "B connected");
    assert_eq!(a.data_channel_state(dc_a), Some(DataChannelState::Open), "dc_a open");
    let dc_b = dc_b.expect("peer B received DataChannelOpened('chat')");

    // Send 100 strings and a maximum-sized binary message.
    a.set_data_channel_buffered_amount_low_threshold(dc_a, 4096);
    for i in 0..100u32 {
        a.send_data_channel(dc_a, DataChannelPayload::Text(format!("msg-{i:03}")))
            .expect("send text");
    }
    let big_bin: Vec<u8> = (0..262_144usize).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
    a.send_data_channel(dc_a, DataChannelPayload::Binary(big_bin.clone()))
        .expect("send 256 KiB binary");
    assert!(
        a.data_channel_buffered_amount(dc_a) > 4096,
        "bufferedAmount must reflect queued bytes synchronously after send()"
    );

    // Also send a reverse message B -> A.
    b.send_data_channel(dc_b, DataChannelPayload::Text("ack-from-b".into()))
        .expect("B send text");

    ev_a.clear();
    ev_b.clear();
    let mut got_strings = Vec::new();
    let mut got_binary = None;
    let mut got_low = false;
    let mut got_from_b = false;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        pump_pair(&mut a, &mut b, &mut ev_a, &mut ev_b);
        for ev in ev_b.drain(..) {
            if let RtcEvent::DataChannelMessage { id, payload } = ev {
                assert_eq!(id, dc_b);
                match payload {
                    DataChannelPayload::Text(s) => got_strings.push(s),
                    DataChannelPayload::Binary(bin) => got_binary = Some(bin),
                }
            }
        }
        for ev in ev_a.drain(..) {
            match ev {
                RtcEvent::DataChannelBufferedAmountLow { id } if id == dc_a => got_low = true,
                RtcEvent::DataChannelMessage { id, payload } if id == dc_a => {
                    if payload == DataChannelPayload::Text("ack-from-b".into()) {
                        got_from_b = true;
                    }
                }
                _ => {}
            }
        }
        if got_strings.len() == 100
            && got_binary.is_some()
            && got_low
            && got_from_b
            && a.data_channel_buffered_amount(dc_a) == 0
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(got_strings.len(), 100, "all 100 string messages received");
    for (i, s) in got_strings.iter().enumerate() {
        assert_eq!(s, &format!("msg-{i:03}"), "exact ordering preserved");
    }
    assert_eq!(got_binary.as_deref(), Some(big_bin.as_slice()), "256 KiB binary intact");
    assert!(got_low, "bufferedAmountLow event fired as drain completed");
    assert!(got_from_b, "reverse direction B->A delivered");
    assert_eq!(a.data_channel_buffered_amount(dc_a), 0);

    a.close();
    b.close();
    assert_eq!(a.connection_state(), PeerConnectionState::Closed);
    assert_eq!(b.connection_state(), PeerConnectionState::Closed);
}

struct MockVideoCapture {
    width: u32,
    height: u32,
    fps: u32,
    frame_counter: AtomicU32,
    stopped: Arc<AtomicBool>,
}

impl VideoCaptureHandle for MockVideoCapture {
    fn actual_settings(&self) -> (u32, u32, u32) {
        (self.width, self.height, self.fps)
    }
    fn poll_latest_frame(&self) -> Option<CapturedVideoFrame> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let idx = self.frame_counter.fetch_add(1, Ordering::Relaxed);
        let nv12 = synthetic_nv12(self.width, self.height, idx)?;
        let surface = make_cpu_nv12_surface(
            u64::from(idx + 1),
            i64::from(idx) * 33_333_333,
            self.width,
            self.height,
            nv12,
            None,
        );
        Some(CapturedVideoFrame {
            surface,
            timestamp_us: u64::from(idx) * 33_333,
        })
    }
    fn apply_constraints(&self, _params: &VideoCaptureParams) -> Result<(u32, u32, u32), String> {
        Ok((self.width, self.height, self.fps))
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
}

struct MockAudioCapture {
    sample_cursor: AtomicU32,
    stopped: Arc<AtomicBool>,
}

impl AudioCaptureHandle for MockAudioCapture {
    fn actual_settings(&self) -> (u32, u8, bool) {
        (48_000, 1, true)
    }
    fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let start = self.sample_cursor.fetch_add(960, Ordering::Relaxed);
        let mut samples = Vec::with_capacity(960);
        for i in 0..960u32 {
            let t = f64::from(start + i) / 48_000.0;
            samples.push((0.5 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as f32);
        }
        out.push(CapturedAudioChunk {
            samples,
            sample_rate: 48_000,
            channels: 1,
            timestamp_us: u64::from(start) * 1_000_000 / 48_000,
        });
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
}

struct MockHost {
    video_stopped: Arc<AtomicBool>,
    audio_stopped: Arc<AtomicBool>,
    last_state: Mutex<ActiveCaptureState>,
}

impl MediaDeviceHost for MockHost {
    fn enumerate_raw_devices(&self) -> Vec<RawMediaDeviceInfo> {
        Vec::new()
    }
    fn cached_permission(&self, _origin: &str, _kind: MediaDeviceKind) -> Option<PermissionScope> {
        None
    }
    fn set_origin_permission(&self, _origin: &str, _kind: MediaDeviceKind, _scope: PermissionScope) {}
    fn open_video_capture(
        &self,
        _params: &VideoCaptureParams,
        _wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn VideoCaptureHandle>, String> {
        Ok(Box::new(MockVideoCapture {
            width: 160,
            height: 120,
            fps: 30,
            frame_counter: AtomicU32::new(0),
            stopped: Arc::clone(&self.video_stopped),
        }))
    }
    fn open_audio_capture(
        &self,
        _params: &AudioCaptureParams,
        _wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn AudioCaptureHandle>, String> {
        Ok(Box::new(MockAudioCapture {
            sample_cursor: AtomicU32::new(0),
            stopped: Arc::clone(&self.audio_stopped),
        }))
    }
    fn open_audio_output(&self) -> Option<Box<dyn LiveAudioOutputSink>> {
        None
    }
    fn on_capture_state_changed(&self, state: ActiveCaptureState) {
        *self.last_state.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }
}

fn goertzel_power(samples: &[f32], freq_hz: f64, sample_rate: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let omega = 2.0 * std::f64::consts::PI * freq_hz / sample_rate;
    let coeff = 2.0 * omega.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &x in samples {
        let s0 = f64::from(x) + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2) / (samples.len() as f64)
}

#[test]
fn rtc_loopback_audio_opus_and_video_h264() {
    let video = common::sends_h264();
    let policy = RtcPolicyConfig::for_loopback_tests();
    let mut a =
        RtcPeerConnection::new("http://localhost:8080", RtcConfiguration::default(), policy.clone(), true)
            .expect("peer A");
    let mut b =
        RtcPeerConnection::new("http://localhost:8080", RtcConfiguration::default(), policy, true)
            .expect("peer B");

    let video_stopped = Arc::new(AtomicBool::new(false));
    let audio_stopped = Arc::new(AtomicBool::new(false));
    let local_video = Arc::new(MediaStreamTrack::new_video(
        "MockCam".into(),
        LiveVideoTrackSource::new_capture(
            Box::new(MockVideoCapture {
                width: 160,
                height: 120,
                fps: 30,
                frame_counter: AtomicU32::new(0),
                stopped: Arc::clone(&video_stopped),
            }),
            "cam0".into(),
            "grp0".into(),
            TrackCapabilities::default(),
        ),
    ));
    let local_audio = Arc::new(MediaStreamTrack::new_audio(
        "MockMic".into(),
        LiveAudioTrackSource::new_capture(
            Box::new(MockAudioCapture {
                sample_cursor: AtomicU32::new(0),
                stopped: Arc::clone(&audio_stopped),
            }),
            "mic0".into(),
            "grp0".into(),
            TrackCapabilities::default(),
        ),
    ));

    let microphone = a.add_track(Arc::clone(&local_audio), vec!["local-stream".into()])
        .expect("add audio");
    a.add_track(Arc::clone(&local_video), vec!["local-stream".into()])
        .expect("add video");

    negotiate(&mut a, &mut b);

    let mut ev_a = Vec::new();
    let mut ev_b = Vec::new();
    let mut remote_video_id: Option<TrackId> = None;
    let mut remote_audio_id: Option<TrackId> = None;

    let mut decoded_video_frames = 0u32;
    let mut last_video_seq = 0u64;
    let mut decoded_audio_chunks = 0u32;
    let mut decoded_pcm = Vec::new();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        pump_pair(&mut a, &mut b, &mut ev_a, &mut ev_b);
        for ev in ev_b.drain(..) {
            if let RtcEvent::Track { track_id, .. } = ev {
                if let Some(track) = b.track_by_id(track_id) {
                    if track.video_source().is_some() {
                        remote_video_id = Some(track_id);
                    } else if track.audio_source().is_some() {
                        remote_audio_id = Some(track_id);
                    }
                }
            }
        }
        ev_a.clear();

        if let Some(vid) = remote_video_id {
            if let Some(src) = b.track_by_id(vid).and_then(|t| t.video_source()) {
                let seq = src.frame_seq();
                if seq > last_video_seq {
                    if let Some((s, surf)) = src.latest_frame() {
                        last_video_seq = s;
                        assert_eq!((surf.width, surf.height), (160, 120));
                        let non_zero_luma = match &surf.backing {
                            VideoFrameBacking::CpuBytes(bytes) => {
                                assert_eq!(surf.layout, VideoPixelLayout::CpuNv12);
                                bytes.iter().take(160 * 120).any(|&y| y > 24)
                            }
                            VideoFrameBacking::GpuHandle { handle, .. } => *handle != 0,
                            VideoFrameBacking::HostRef(_) => false,
                        };
                        assert!(non_zero_luma, "decoded video frame must have non-zero luma");
                        decoded_video_frames += 1;
                    }
                }
            }
        }

        if let Some(aid) = remote_audio_id {
            if let Some(src) = b.track_by_id(aid).and_then(|t| t.audio_source()) {
                let mut chunks = Vec::new();
                src.drain_chunks(&mut chunks);
                for c in chunks {
                    assert_eq!(c.sample_rate, 48_000);
                    decoded_audio_chunks += 1;
                    assert_eq!(c.channels, 2, "Opus is stereo whatever its sender had");
                    decoded_pcm.extend(c.samples.iter().step_by(2));
                }
            }
        }

        if (decoded_video_frames >= 3 || !video) && decoded_audio_chunks >= 5 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    assert!(remote_video_id.is_some(), "Peer B received remote video track");
    assert!(remote_audio_id.is_some(), "Peer B received remote audio track");
    if video {
        assert!(decoded_video_frames >= 3, "expected >= 3 decoded H.264 frames, got {decoded_video_frames}");
    } else {
        assert_eq!(decoded_video_frames, 0, "no H.264 encoder here, so no picture is sent");
    }
    assert!(
        decoded_audio_chunks >= 5,
        "expected >= 5 decoded Opus 48 kHz chunks, got {decoded_audio_chunks}"
    );

    // Verify decoded Opus PCM carries strong 440 Hz tone energy (dominant over off-tone 1200 Hz).
    let skip = decoded_pcm.len().min(480); // skip initial encoder lookahead transient
    let tail = &decoded_pcm[skip..];
    let p440 = goertzel_power(tail, 440.0, 48_000.0);
    let p1200 = goertzel_power(tail, 1200.0, 48_000.0);
    assert!(p440 > 1.0, "expected strong 440 Hz energy, got {p440}");
    assert!(p440 > p1200 * 10.0, "440 Hz ({p440}) must dominate off-tone 1200 Hz ({p1200})");

    // Wait one stats publish cycle (50 ms) and verify getStats() reports live packet/byte counts.
    thread::sleep(Duration::from_millis(70));
    let stats_a = a.get_stats();
    let stats_b = b.get_stats();
    let sent_ok = stats_a.entries.iter().any(|e| {
        matches!(e, RtcStatEntry::OutboundRtp { packets_sent, bytes_sent, .. } if *packets_sent > 0 && *bytes_sent > 0)
    });
    let recv_ok = stats_b.entries.iter().any(|e| {
        matches!(e, RtcStatEntry::InboundRtp { packets_received, bytes_received, .. } if *packets_received > 0 && *bytes_received > 0)
    });
    assert!(sent_ok, "Peer A getStats() must report non-zero outbound packets/bytes");
    assert!(recv_ok, "Peer B getStats() must report non-zero inbound packets/bytes");

    // The same stream goes on as G.711, and with key presses in its place.
    let mut parameters = a.sender_parameters(microphone).unwrap();
    parameters.encodings[0].codec = rtp_capabilities(TrackKind::Audio).codecs.into_iter().find(|c| c.mime_type == "audio/PCMU");
    a.set_sender_parameters(microphone, parameters).unwrap();
    assert_eq!(a.insert_dtmf(microphone, "1e", 40, 30), Err(RtcError::InvalidCharacterError("'E' is not a tone".into())));
    assert_eq!(a.insert_dtmf(microphone, "7,b", 10, 0), Ok(true));
    assert_eq!(a.insert_dtmf(microphone, "a,", 10, 0), Ok(false), "a step is due already");
    assert_eq!(a.play_tone(microphone), Some(ToneChange { tone: "A".into(), next_in_ms: Some(70) }));
    assert_eq!(a.tone_buffer(microphone), ",");
    let track = remote_audio_id.and_then(|id| b.track_by_id(id)).unwrap();
    let heard = track.audio_source().unwrap();
    let mut pcm = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while pcm.len() < 4_800 && Instant::now() < deadline {
        let mut chunks = Vec::new();
        heard.drain_chunks(&mut chunks);
        pcm.extend(chunks.into_iter().filter(|c| c.channels == 1).flat_map(|c| c.samples));
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(track.settings().channel_count, Some(1));
    let (p440, p1200) = (goertzel_power(&pcm[960..], 440.0, 48_000.0), goertzel_power(&pcm[960..], 1200.0, 48_000.0));
    assert!(p440 > 1.0 && p440 > p1200 * 10.0, "G.711 carries the tone: {p440} and {p1200}");
    assert_eq!(a.play_tone(microphone), Some(ToneChange { tone: ",".into(), next_in_ms: Some(2_000) }));
    assert_eq!(a.play_tone(microphone), Some(ToneChange { tone: String::new(), next_in_ms: None }));
    a.replace_track(microphone, None).unwrap();
    assert!(!a.can_insert_dtmf(microphone) && a.play_tone(microphone).is_none());

    a.close();
    b.close();
}

#[test]
fn rtc_resource_limits_and_teardown() {
    // 1. Default RtcPolicyConfig MUST reject WebRTC (strictly opt-in!).
    let mut default_engine = RtcEngine::new(
        "https://example.com".into(),
        RtcPolicyConfig::default(),
        MediaDevicePolicy::DenyByDefault,
        None,
    );
    assert!(matches!(
        default_engine.create_peer_connection(RtcConfiguration::default()),
        Err(RtcError::NotAllowedError(_))
    ));

    // 2. Opted-in engine enforces 16 PC cap, 64 DataChannel cap, and RAII capture teardown on drop.
    let video_stopped = Arc::new(AtomicBool::new(false));
    let audio_stopped = Arc::new(AtomicBool::new(false));
    let host = Arc::new(MockHost {
        video_stopped: Arc::clone(&video_stopped),
        audio_stopped: Arc::clone(&audio_stopped),
        last_state: Mutex::new(ActiveCaptureState::default()),
    });
    {
        let mut engine = RtcEngine::new(
            "http://localhost:8080".into(),
            RtcPolicyConfig::for_loopback_tests(),
            MediaDevicePolicy::DenyByDefault,
            Some(host.clone()),
        );
        // Before permission grant, getUserMedia must reject with NotAllowedError.
        assert!(matches!(
            engine.open_local_capture(
                Some(VideoCaptureParams::default()),
                None,
                Arc::new(|| {}),
            ),
            Err(RtcError::NotAllowedError(_))
        ));

        // Grant camera & mic, open capture, verify hardware is live.
        engine.grant_permission(MediaDeviceKind::VideoInput, PermissionScope::AllowOnce);
        engine.grant_permission(MediaDeviceKind::AudioInput, PermissionScope::AllowOnce);
        let stream = engine
            .open_local_capture(
                Some(VideoCaptureParams::default()),
                Some(AudioCaptureParams::default()),
                Arc::new(|| {}),
            )
            .expect("capture opened after grant");
        assert_eq!(stream.tracks().len(), 2);
        assert!(!video_stopped.load(Ordering::Acquire));
        assert!(!audio_stopped.load(Ordering::Acquire));

        // Create 16 peer connections -> succeed; 17th -> QuotaExceededError!
        let mut pc_ids = Vec::new();
        for _ in 0..16 {
            pc_ids.push(
                engine
                    .create_peer_connection(RtcConfiguration::default())
                    .expect("PC within 16 limit"),
            );
        }
        assert!(matches!(
            engine.create_peer_connection(RtcConfiguration::default()),
            Err(RtcError::QuotaExceededError(_))
        ));

        // Create 64 DataChannels on PC #1 -> succeed; 65th -> QuotaExceededError!
        let pc = engine.peer_mut(pc_ids[0]).unwrap();
        for i in 0..64 {
            pc.create_data_channel(format!("dc-{i}"), DataChannelInit::default())
                .expect("DC within 64 limit");
        }
        assert!(matches!(
            pc.create_data_channel("dc-64", DataChannelInit::default()),
            Err(RtcError::QuotaExceededError(_))
        ));
        drop(stream);
        // The page let go of its last tracks: the devices close, whatever the engine still does.
        assert!(video_stopped.load(Ordering::Acquire) && audio_stopped.load(Ordering::Acquire));
        assert_eq!(engine.active_capture_state(), ActiveCaptureState::default());

        video_stopped.store(false, Ordering::Release);
        audio_stopped.store(false, Ordering::Release);
        let stream = engine.open_local_capture(Some(Default::default()), Some(Default::default()), Arc::new(|| {})).unwrap();
        drop(engine);
        assert!(stream.tracks().iter().all(|t| t.ready_state() == TrackReadyState::Ended));
    }
    assert!(
        video_stopped.load(Ordering::Acquire),
        "dropping RtcEngine must immediately call VideoCaptureHandle::stop()"
    );
    assert!(
        audio_stopped.load(Ordering::Acquire),
        "dropping RtcEngine must immediately call AudioCaptureHandle::stop()"
    );
}

#[test]
fn cloned_track_keeps_indicator_active_until_last_clone_stops() {
    let stopped = || Arc::new(AtomicBool::new(false));
    let host = Arc::new(MockHost { video_stopped: stopped(), audio_stopped: stopped(), last_state: Mutex::default() });
    let engine = || RtcEngine::new("https://app.example".into(), RtcPolicyConfig::default(),
        MediaDevicePolicy::AllowAllForTests, Some(host.clone()));
    let open = |engine: &mut RtcEngine| {
        host.video_stopped.store(false, Ordering::Release);
        host.audio_stopped.store(false, Ordering::Release);
        engine.open_local_capture(Some(Default::default()), Some(Default::default()), Arc::new(|| {})).unwrap()
    };
    // The video and audio tracks the indicator counts, and whether it agrees with the devices.
    let shown = |engine: &RtcEngine| {
        let state = engine.active_capture_state();
        assert_eq!((state.camera_active, state.mic_active),
            (!host.video_stopped.load(Ordering::Acquire), !host.audio_stopped.load(Ordering::Acquire)));
        (state.active_video_tracks, state.active_audio_tracks)
    };
    let cloned = |stream: &MediaStream| {
        let clones = [0, 1].map(|i| stream.tracks()[i].clone_track());
        for (original, copy) in stream.tracks().iter().zip(&clones) {
            assert_ne!(original.id_string(), copy.id_string());
            original.set_enabled(false);
            assert!(copy.enabled());
        }
        stream.tracks().iter().for_each(|t| t.stop());
        assert!(stream.tracks().iter().all(|t| t.ready_state() == TrackReadyState::Ended));
        for track in stream.tracks() {
            let ended = track.clone_track();
            assert!(!ended.enabled());
            assert_eq!(ended.ready_state(), TrackReadyState::Ended);
            assert_eq!(ended.source().live_tracks(), 1);
        }
        clones
    };
    // What the device delivers now, through any track of it.
    let frame = |track: &MediaStreamTrack| track.video_source().unwrap().poll_capture();
    let sound = |track: &MediaStreamTrack| {
        let mut chunks = Vec::new();
        track.audio_source().unwrap().drain_chunks(&mut chunks);
        chunks.len()
    };

    let mut page = engine();
    let stream = open(&mut page);
    assert_eq!(shown(&page), (1, 1));
    let before = frame(&stream.tracks()[0]);
    let [video, audio] = cloned(&stream);
    assert_eq!(shown(&page), (1, 1), "the originals stopped, the clones record on");
    drop(stream);
    assert_eq!(shown(&page), (1, 1));
    assert!(before.is_some() && frame(&video) > before, "new pictures arrive");
    assert!(sound(&audio) > 0, "new sound arrives");
    let third = video.clone_track();
    assert_eq!(shown(&page), (2, 1));
    audio.stop();
    assert_eq!((shown(&page), sound(&audio)), ((2, 0), 0));
    video.stop();
    assert_eq!(shown(&page), (1, 0));
    drop(third);
    assert_eq!((shown(&page), frame(&video)), ((0, 0), None));

    // Each opening is a capture of its own, under the permission it was opened with.
    let stream = open(&mut page);
    let [old, audio] = cloned(&stream);
    let first: Vec<_> = page.captures().collect();
    assert_eq!(first.iter().map(|c| (c.permission, c.kind, c.live_tracks)).collect::<Vec<_>>(),
        [(MediaDeviceKind::VideoInput, TrackKind::Video, 1), (MediaDeviceKind::AudioInput, TrackKind::Audio, 1)]);
    // Revoking one kind leaves the other's clone recording, shown, and in reach of the next revoke.
    page.revoke_capture(true, false);
    assert_eq!((shown(&page), frame(&old)), ((0, 1), None));
    assert!(sound(&audio) > 0);
    assert!(host.last_state.lock().unwrap().mic_active);
    page.revoke_capture(false, true);
    assert_eq!((shown(&page), sound(&audio)), ((0, 0), 0));
    assert_eq!(*host.last_state.lock().unwrap(), ActiveCaptureState::default());
    let _stream = open(&mut page);
    drop((old, audio));
    assert_eq!(shown(&page), (1, 1), "the end of a revoked capture's tracks is not this one's");
    assert!(page.captures().all(|c| first.iter().all(|f| f.incarnation != c.incarnation)));

    // A navigation ends the clones too.
    let mut page = engine();
    let clones = cloned(&open(&mut page));
    assert_eq!(shown(&page), (1, 1));
    page.shutdown_all();
    assert_eq!((shown(&page), frame(&clones[0]), sound(&clones[1])), ((0, 0), None, 0));
    assert!(clones.iter().all(|t| t.ready_state() == TrackReadyState::Ended));
    assert_eq!(*host.last_state.lock().unwrap(), ActiveCaptureState::default());
}

#[test]
fn rtc_corrupt_sdp_stun_dtls_sctp_never_panics() {
    // Deterministic xorshift64 fuzz generator (zero external deps).
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let id = ServerIdentity::generate().unwrap();
    let policy = IceSecurityPolicy {
        allow_loopback_ice: true,
        allow_private_ice: false,
        enforce_lan_guard: false,
    };
    let peer_addr: SocketAddr = "127.0.0.1:45000".parse().unwrap();
    let mut ice = IceFull::new(IceRole::Controlling, "ufrag".into(), "pwd1234567890".into(), 9, policy);
    ice.set_remote_credentials("rem".into(), "rempwd123456".into());
    let mut turn = TurnClient::new(peer_addr, "u".into(), "p".into(), policy).unwrap();
    turn.allocate(0);

    // Deterministic SRTP keys via DTLS mutual handshake for RtpMux fuzzing.
    let mut s_dtls = DtlsServer::with_remote_fingerprint(&id, id.fingerprint(), 0).unwrap();
    let mut c_dtls = DtlsClient::with_identity(id.fingerprint(), &id, true, 0).unwrap();
    for step in 0..6 {
        while let Some(p) = c_dtls.transmit() { let _ = s_dtls.receive(&p, step * 10); }
        while let Some(p) = s_dtls.transmit() { let _ = c_dtls.receive(&p, step * 10); }
    }
    let keys: SrtpKeys = c_dtls.srtp_keys().unwrap();
    let mut mux = RtpMux::new(&keys, "me").unwrap();
    let mut sctp_init = Sctp::initiator_webrtc(5000, 5000, [1; 8], 0);
    let mut sctp_resp = Sctp::responder_webrtc(5000, [2; 32], 0);

    // 1. Targeted hostile SDP corpus (oversized, weak hash, broken attributes, UTF-8 edge cases).
    let big_sdp = "a=".repeat(150_000);
    for bad_sdp in [
        "",
        "\0\0\r\n",
        "v=99\r\n",
        "v=0\r\nm=audio badport RTP/AVP 0\r\n",
        "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=fingerprint:sha-1 AA:BB\r\n",
        "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=fingerprint:md5 00:11\r\n",
        "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=candidate:1 1 udp 99999999999999999999 127.0.0.1 99999 typ host\r\n",
        "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=extmap:999/foo\r\na=rtpmap:999 /\r\na=ssrc:abc\r\n",
        big_sdp.as_str(),
    ] {
        let _ = sdp_jsep::parse_sdp(bad_sdp);
        let _ = IceCandidate::parse_sdp(bad_sdp);
    }

    // 2. Hostile binary packets across STUN/ICE, TURN, mDNS, DTLS12 mutual auth, SCTP/DCEP/PR-SCTP, SRTP/RTCP.
    let crafted: &[&[u8]] = &[
        &[],
        &[0],
        &[0x40, 0x00, 0xff, 0xff], // truncated ChannelData
        &[0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42], // short STUN
        &[22, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 3, 0, 0, 1, 0], // bad DTLS HVR
        &[22, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 13, 0, 0, 4, 0, 0, 0, 0], // bad CertReq
        &[22, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 15, 0, 0, 4, 0, 0, 0, 0], // bad CertVerify
        &[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 0x0c, 0, 1, 0, 1], // cyclic mDNS pointer
        &[0x03, 0x00, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff], // overflow DCEP OPEN
        &[0x80, 0xc8, 0xff, 0xff, 0, 0, 0, 1, 0, 0, 0, 2], // corrupt RTCP
        &[0x90, 102, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xbe, 0xde, 0xff, 0xff], // corrupt RTP ext
    ];

    for (idx, pkt) in crafted.iter().enumerate() {
        let now = (idx as u64 + 1) * 10;
        ice.receive_stun(pkt, peer_addr, now);
        let _ = turn.receive(pkt, now);
        let _ = mdns::parse_packet(pkt);
        let _ = dcep::decode(pkt);
        let _ = pr_sctp::ForwardTsn::decode(pkt);
        let _ = pr_sctp::decode_reconfig(pkt);
        sctp_init.receive(pkt, now);
        sctp_resp.receive(pkt, now);
        let _ = mux.receive_packet(pkt, now as f64 / 1000.0);
        let mut srv = DtlsServer::with_remote_fingerprint(&id, id.fingerprint(), now).unwrap();
        let mut cli = DtlsClient::with_identity(id.fingerprint(), &id, true, now).unwrap();
        let _ = srv.receive(pkt, now);
        let _ = cli.receive(pkt, now);
    }

    // 3. 250 random-mutation fuzz iterations across all parsers & state machines.
    let mut buf = Vec::with_capacity(256);
    for iter in 0..250u64 {
        let len = (next_u64() as usize) % 240;
        buf.clear();
        for _ in 0..len {
            buf.push((next_u64() & 0xff) as u8);
        }
        // Also test prefixing valid DTLS/STUN/TURN/RTP first bytes to exercise deeper branches.
        if !buf.is_empty() {
            let prefixes = [0u8, 1, 22, 23, 0x40, 0x80, 0x90];
            buf[0] = prefixes[(iter as usize) % prefixes.len()];
        }
        let now = iter * 10;
        ice.receive_stun(&buf, peer_addr, now);
        let _ = turn.receive(&buf, now);
        let _ = mdns::parse_packet(&buf);
        let _ = dcep::decode(&buf);
        let _ = pr_sctp::ForwardTsn::decode(&buf);
        let _ = pr_sctp::decode_reconfig(&buf);
        sctp_init.receive(&buf, now);
        sctp_resp.receive(&buf, now);
        let _ = mux.receive_packet(&buf, now as f64 / 1000.0);
        if let Ok(s) = std::str::from_utf8(&buf) {
            let _ = sdp_jsep::parse_sdp(s);
            let _ = IceCandidate::parse_sdp(s);
        }
        let mut srv = DtlsServer::with_remote_fingerprint(&id, id.fingerprint(), now).unwrap();
        let mut cli = DtlsClient::with_identity(id.fingerprint(), &id, true, now).unwrap();
        let _ = srv.receive(&buf, now);
        let _ = cli.receive(&buf, now);
    }

    // 4. Verify RtcPeerConnection rejects hostile remote SDP without panicking.
    let mut pc = RtcPeerConnection::new(
        "http://localhost:8080",
        RtcConfiguration::default(),
        RtcPolicyConfig::for_loopback_tests(),
        true,
    )
    .unwrap();
    assert!(pc
        .set_remote_description(SessionDescription {
            sdp_type: SdpType::Offer,
            sdp: "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=fingerprint:sha-1 AA:BB:CC\r\n".into(),
        })
        .is_err());
    pc.close();
}

#[test]
fn rtc_sender_without_a_track_is_silent_at_once() {
    let peer = || RtcPeerConnection::new("http://localhost:8080", RtcConfiguration::default(), RtcPolicyConfig::for_loopback_tests(), true).unwrap();
    let (mut a, mut b, mut ev_a, mut ev_b) = (peer(), peer(), Vec::new(), Vec::new());
    let capture = MockAudioCapture { sample_cursor: AtomicU32::new(0), stopped: Arc::new(AtomicBool::new(false)) };
    let source = LiveAudioTrackSource::new_capture(Box::new(capture), "mic0".into(), "grp0".into(), TrackCapabilities::default());
    a.add_track(Arc::new(MediaStreamTrack::new_audio("MockMic".into(), source)), vec!["s".into()]).unwrap();
    negotiate(&mut a, &mut b);
    let heard = Arc::clone(&b.transceivers()[0].receiver.track);
    let deadline = Instant::now() + Duration::from_secs(8);
    while heard.muted() {
        assert!(Instant::now() < deadline, "the microphone is not heard");
        pump_pair(&mut a, &mut b, &mut ev_a, &mut ev_b);
        thread::sleep(Duration::from_millis(1));
    }
    let (id, sender) = (a.transceivers()[0].id, a.transceivers()[0].sender.id);
    a.replace_track(sender, None).unwrap();
    for direction in [TransceiverDirection::Inactive, TransceiverDirection::SendRecv] {
        a.set_transceiver_direction(id, direction).unwrap();
        negotiate(&mut a, &mut b);
        assert!(heard.muted());
    }
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(1));
        assert!(heard.muted(), "nothing is sent, so nothing can arrive");
    }
}

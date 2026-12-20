#![forbid(unsafe_code)]

use makepad_opus::{Channels, Decoder};
use makepad_web_ai_host::HostSpeechBackend;
use makepad_web_runtime::{
    AudioAutoplayPolicy, AuthenticatedPeer, BrowserContextId, CapabilityBroker, CapabilityLifetime, CapabilityScope,
    DocIncarnation, FrameId, PageSession, ProcessIncarnation, RuntimeConfig, RuntimeEvent, TabHandle, WakeFn,
};
use makepad_web_types::rtc::{
    ActiveCaptureState, AudioCaptureHandle, AudioCaptureParams, CapturedAudioChunk, LiveAudioOutputSink,
    MediaDeviceHost, MediaDeviceKind, PermissionScope, RawMediaDeviceInfo, VideoCaptureHandle, VideoCaptureParams,
};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use makepad_webm_demux::{WebmCodec, WebmEvent, WebmStreamParser};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

struct Mic(AtomicBool);
impl AudioCaptureHandle for Mic {
    fn actual_settings(&self) -> (u32, u8, bool) { (48_000, 1, false) }
    fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>) {
        if self.0.load(Ordering::Acquire) { return; }
        let samples = (0..1536).map(|i| (std::f32::consts::TAU * i as f32 / 96.).sin() * 0.4).collect();
        out.push(CapturedAudioChunk { samples, sample_rate: 48_000, channels: 1, timestamp_us: 0 });
    }
    fn stop(&self) { self.0.store(true, Ordering::Release); }
}

struct Speaker(Arc<AtomicBool>);
impl LiveAudioOutputSink for Speaker {
    fn push_pcm_48k_stereo(&self, pcm: &[f32]) {
        if pcm.iter().any(|s| s.abs() > 0.01) { self.0.store(true, Ordering::Release); }
    }
    fn set_volume(&self, _: f32) {}
    fn set_muted(&self, _: bool) {}
}

#[derive(Default)]
struct Devices {
    revoked: AtomicBool,
    audible: Arc<AtomicBool>,
}
impl MediaDeviceHost for Devices {
    fn enumerate_raw_devices(&self) -> Vec<RawMediaDeviceInfo> { Vec::new() }
    fn cached_permission(&self, origin: &str, kind: MediaDeviceKind) -> Option<PermissionScope> {
        (origin == "https://audio.test" && kind == MediaDeviceKind::AudioInput)
            .then(|| if self.revoked.load(Ordering::Acquire) { PermissionScope::Denied } else { PermissionScope::AllowOrigin })
    }
    fn set_origin_permission(&self, _: &str, _: MediaDeviceKind, scope: PermissionScope) {
        self.revoked.store(!scope.is_granted(), Ordering::Release);
    }
    fn open_video_capture(&self, _: &VideoCaptureParams, _: WakeFn) -> Result<Box<dyn VideoCaptureHandle>, String> {
        panic!("no camera permission")
    }
    fn open_audio_capture(&self, _: &AudioCaptureParams, _: WakeFn) -> Result<Box<dyn AudioCaptureHandle>, String> {
        assert!(!self.revoked.load(Ordering::Acquire));
        Ok(Box::new(Mic(AtomicBool::new(false))))
    }
    fn open_audio_output(&self) -> Option<Box<dyn LiveAudioOutputSink>> { Some(Box::new(Speaker(self.audible.clone()))) }
    fn on_capture_state_changed(&self, _: ActiveCaptureState) {}
}

fn eval(page: &mut PageSession, js: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: js.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "JS failed {value} in {js}");
            Some(value)
        }
        _ => None,
    }).expect("script ran")
}

#[test]
fn w4b_media_recorder_and_web_speech_roundtrip() {
    let backend = Arc::new(HostSpeechBackend::with_stub());
    let devices = Arc::new(Devices::default());
    let (wake, ready) = mpsc::channel();
    let mut config = RuntimeConfig {
        speech: Some(backend.clone()),
        media_device_host: Some(devices.clone()),
        audio_autoplay: AudioAutoplayPolicy::Allow,
        wake: Some(Arc::new(move || { let _ = wake.send(()); })),
        ..RuntimeConfig::default()
    };
    let broker = Arc::new(CapabilityBroker::new());
    let peer = AuthenticatedPeer { context_id: BrowserContextId(1), process_incarnation: ProcessIncarnation(2) };
    let (tab_id, frame_id, doc_incarnation) = (TabHandle(3), FrameId(4), DocIncarnation(5));
    let origin = makepad_web_net::Url::parse("https://audio.test/").unwrap().origin();
    broker.bind_frame(peer.context_id, tab_id, frame_id).unwrap();
    let scope = CapabilityScope::AiMediaTap { tab_id, frame_id, doc_incarnation, audio: true, video: false };
    let grant = broker.mint(peer, scope.clone(), CapabilityLifetime::Document { frame_id, doc_incarnation }).unwrap();
    config.bind_ai_document(broker.clone(), peer, tab_id, frame_id, doc_incarnation, origin, false, 0,
        move |asked, _| (asked == &scope).then_some(grant.id));
    let mut page = PageSession::with_transport(Size::new(320., 240.), config, makepad_web_net::MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://audio.test/".into(), html: "<body>".into() }, &mut FixedTextMeasurer);
    eval(&mut page, r#"
        window.log = []; window.recorded = []; window.ended = false; window.chunks = [];
        navigator.mediaDevices.getUserMedia({audio:true}).then(stream => {
            let r = new MediaRecorder(stream, {mimeType:'audio/webm;codecs=opus', audioBitsPerSecond:64000});
            r.ondataavailable = async e => {
                if (e instanceof BlobEvent && e.data instanceof Blob && e.data.size > 0) {
                    chunks.push(e.data.size);
                    recorded = Array.from(new Uint8Array(await e.data.arrayBuffer()));
                }
            };
            r.onstop = () => { ended = true; stream.getTracks()[0].stop() };
            r.onerror = () => log.push('recorder error');
            r.start(50);
            r.pause();
            if (r.state !== 'paused') throw Error('pause');
            r.resume();
            if (r.state !== 'recording') throw Error('resume');
            r.requestData();
            r.stop();
        }, e => log.push(e.name));
        window.rec = new webkitSpeechRecognition();
        rec.interimResults = true;
        rec.onresult = e => {
            let result = e.results[e.resultIndex];
            log.push([result.isFinal, result[0].transcript, result[0].confidence].join('/'));
            if (!result.isFinal) rec.stop();
        };
        rec.onend = () => log.push('end');
        rec.onerror = e => log.push(e.error);
        rec.start();
        let u = new SpeechSynthesisUtterance('Synthetic voice');
        u.voice = speechSynthesis.getVoices()[0];
        u.onstart = () => { speechSynthesis.cancel(); log.push('cancelled') };
        u.onerror = () => log.push('tts error');
        speechSynthesis.speak(u);
        true
    "#);
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        page.poll(&mut FixedTextMeasurer);
        if eval(&mut page, "ended && recorded.length > 0 && log.includes('end') && log.includes('cancelled')") == "true" { break; }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "{}", eval(&mut page, "JSON.stringify([ended, recorded.length, log])"));
        let _ = ready.recv_timeout(page.next_wakeup().unwrap_or(left).min(left));
    }
    assert_eq!(eval(&mut page, "log.filter(s => s.includes('/')).join(',')"), "false/speech/1,true/speech/1");
    assert_eq!(eval(&mut page, "speechSynthesis.speaking"), "false");
    assert_eq!(eval(&mut page, "chunks.length"), "2", "requestData and stop each emit a blob");
    assert_eq!(backend.utterances_spoken(), 1);
    assert!(devices.audible.load(Ordering::Acquire));
    assert_eq!(backend.live_sessions(), 0);

    let data: Vec<u8> = eval(&mut page, "recorded.join(',')").split(',').map(|s| s.parse().unwrap()).collect();
    let mut parser = WebmStreamParser::new();
    let mut decoder = Decoder::new(Channels::Stereo);
    let mut decoded = Vec::new();
    let mut tracks = 0;
    for event in parser.push(&data).expect("WebM") {
        match event {
            WebmEvent::InitSegment(init) => {
                assert_eq!(init.tracks.len(), 1);
                let track = &init.tracks[0];
                assert_eq!(track.codec, WebmCodec::Opus);
                assert!(track.codec_private.starts_with(b"OpusHead"));
                assert_eq!((track.channels, track.sampling_frequency), (2, 48_000));
                tracks += 1;
            }
            WebmEvent::Packet(packet) => {
                let mut out = [0.; 1920];
                assert_eq!(decoder.decode(&packet.bytes, &mut out).expect("Opus packet"), 960);
                let discarded = packet.discard_padding_ns as usize * 48_000 / 1_000_000_000;
                decoded.extend_from_slice(&out[..(960 - discarded) * 2]);
            }
        }
    }
    assert_eq!(tracks, 1);
    assert_eq!(decoded.len() - 2 * 120, 2 * 1536, "trim delay and padding");
    assert!(decoded.iter().any(|s| s.abs() > 0.01));
    eval(&mut page, "rec.start()");
    page.handle_command(PageCommand::RevokeMediaCapture { camera: false, mic: true }, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.includes('not-allowed')"), "true", "capture revoke ends recognition synchronously");
    assert_eq!(backend.live_sessions(), 0);
    assert_eq!(broker.revoke_document(peer.context_id, frame_id, doc_incarnation), 1);
    devices.revoked.store(false, Ordering::Release);
    assert_eq!(eval(&mut page, "try { rec.start(); 'allowed' } catch(e) { e.name }"), "NotAllowedError");
}

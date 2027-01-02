//! WebRTC and media capture end to end through the page runtime: the opt-in defaults, the
//! permission prompt and revoke, device-id privacy, `<video>.srcObject` live playback, a
//! loopback `RTCPeerConnection` pair with data channels, and navigation teardown. A mock
//! `MediaDeviceHost` stands in for the browser: a 640x480 camera, a microphone, a permission
//! store and a log of the capture state it was told.
#![cfg(feature = "rtc")]

use makepad_web_rtc::yuv::{make_cpu_nv12_surface, synthetic_nv12};
use makepad_web_runtime::{
    ActiveCaptureState, MediaDeviceHost, MediaDeviceKind, MediaDevicePolicy, PageSession, PermissionScope,
    RawMediaDeviceInfo, ResourceOp, RtcPolicyConfig, RuntimeConfig, RuntimeEvent,
};
use makepad_web_types::media::VideoHandle;
use makepad_web_types::rtc::{
    WebRtcPolicy, AudioCaptureHandle, AudioCaptureParams, CapturedAudioChunk, CapturedVideoFrame, LiveAudioOutputSink,
    DisplayCapture, MediaDeviceCapabilities, MediaDeviceError, VideoCaptureHandle, VideoCaptureParams,
};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://page.test";

/// What the "browser" saw: stored permissions, the raw ids it was asked to open, every capture
/// handle's stop flag and every capture state it was told.
#[derive(Default)]
struct Host {
    fail_mic: AtomicBool,
    display_requests: AtomicU32,
    perms: Mutex<HashMap<(String, MediaDeviceKind), PermissionScope>>,
    opened_ids: Mutex<Vec<Option<String>>>,
    stops: Mutex<Vec<Arc<AtomicBool>>>,
    states: Mutex<Vec<ActiveCaptureState>>,
}

impl Host {
    fn live_handles(&self) -> usize { self.stops.lock().unwrap().iter().filter(|s| !s.load(Ordering::Acquire)).count() }
    fn last_state(&self) -> ActiveCaptureState { self.states.lock().unwrap().last().cloned().unwrap_or_default() }
}

struct Camera { stopped: Arc<AtomicBool>, n: AtomicU32, width: u32, height: u32 }
impl VideoCaptureHandle for Camera {
    fn actual_settings(&self) -> (u32, u32, u32) { (self.width, self.height, 30) }
    /// A new frame on every poll while running.
    fn poll_latest_frame(&self) -> Option<CapturedVideoFrame> {
        if self.stopped.load(Ordering::Acquire) { return None; }
        let i = self.n.fetch_add(1, Ordering::Relaxed);
        let surface = make_cpu_nv12_surface(u64::from(i) + 1, i64::from(i) * 33_333_333, self.width, self.height, synthetic_nv12(self.width, self.height, i)?, None);
        Some(CapturedVideoFrame { surface, timestamp_us: u64::from(i) * 33_333 })
    }
    fn apply_constraints(&self, _: &VideoCaptureParams) -> Result<(u32, u32, u32), String> { Ok(self.actual_settings()) }
    fn stop(&self) { self.stopped.store(true, Ordering::Release); }
}

struct Mic { stopped: Arc<AtomicBool> }
impl AudioCaptureHandle for Mic {
    fn actual_settings(&self) -> (u32, u8, bool) { (48_000, 1, true) }
    fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>) {
        if !self.stopped.load(Ordering::Acquire) {
            out.push(CapturedAudioChunk { samples: vec![0.0; 480], sample_rate: 48_000, channels: 1, timestamp_us: 0 });
        }
    }
    fn stop(&self) { self.stopped.store(true, Ordering::Release); }
}

#[derive(Clone, Default)]
struct MockHost(Arc<Host>);

impl MockHost {
    fn stop_flag(&self) -> Arc<AtomicBool> {
        let s = Arc::new(AtomicBool::new(false));
        self.0.stops.lock().unwrap().push(s.clone());
        s
    }
}

impl MediaDeviceHost for MockHost {
    fn enumerate_raw_devices(&self) -> Vec<RawMediaDeviceInfo> {
        let dev = |raw: &str, kind, label: &str| RawMediaDeviceInfo {
            raw_device_id: raw.into(), raw_group_id: "raw-group-1".into(), kind, label: label.into(),
            is_default: true, capabilities: MediaDeviceCapabilities::default(),
        };
        vec![dev("raw-cam-1", MediaDeviceKind::VideoInput, "Test Camera"), dev("raw-mic-1", MediaDeviceKind::AudioInput, "Test Microphone")]
    }
    fn cached_permission(&self, origin: &str, kind: MediaDeviceKind) -> Option<PermissionScope> {
        self.0.perms.lock().unwrap().get(&(origin.to_string(), kind)).copied()
    }
    fn set_origin_permission(&self, origin: &str, kind: MediaDeviceKind, scope: PermissionScope) {
        self.0.perms.lock().unwrap().insert((origin.to_string(), kind), scope);
    }
    fn open_video_capture(&self, p: &VideoCaptureParams, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn VideoCaptureHandle>, String> {
        self.0.opened_ids.lock().unwrap().push(p.raw_device_id.clone());
        Ok(Box::new(Camera { stopped: self.stop_flag(), n: AtomicU32::new(0),
            width: p.ideal_width.min(640), height: p.ideal_height.min(480) }))
    }
    fn open_audio_capture(&self, _: &AudioCaptureParams, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn AudioCaptureHandle>, String> {
        if self.0.fail_mic.load(Ordering::Acquire) { return Err("microphone unavailable".into()); }
        Ok(Box::new(Mic { stopped: self.stop_flag() }))
    }
    fn open_display_capture(&self, _: &VideoCaptureParams, audio: Option<&AudioCaptureParams>, _: Arc<dyn Fn() + Send + Sync>)
        -> Result<DisplayCapture, MediaDeviceError> {
        self.0.display_requests.fetch_add(1, Ordering::Relaxed);
        Ok(DisplayCapture {
            video: Box::new(Camera { stopped: self.stop_flag(), n: AtomicU32::new(0), width: 320, height: 240 }),
            audio: audio.map(|_| Box::new(Mic { stopped: self.stop_flag() }) as Box<dyn AudioCaptureHandle>),
        })
    }
    fn open_audio_output(&self) -> Option<Box<dyn LiveAudioOutputSink>> { None }
    fn on_capture_state_changed(&self, state: ActiveCaptureState) { self.0.states.lock().unwrap().push(state); }
}

struct Page { p: PageSession, host: MockHost, wake: mpsc::Receiver<()>, log: Vec<RuntimeEvent> }

impl Page {
    /// A page at `https://page.test/`; `host` puts the mock browser behind `navigator.mediaDevices`.
    fn new(policy: MediaDevicePolicy, rtc: RtcPolicyConfig, with_host: bool, html: &str) -> Self {
        let host = MockHost::default();
        let (notify, wake) = mpsc::channel();
        let config = RuntimeConfig {
            media_device_policy: policy,
            media_device_host: with_host.then(|| Arc::new(host.clone()) as Arc<dyn MediaDeviceHost>),
            rtc_config: rtc,
            wake: Some(Arc::new(move || { let _ = notify.send(()); })),
            ..RuntimeConfig::default()
        };
        let mut p = PageSession::with_transport(Size::new(400.0, 300.0), config, makepad_web_net::MockTransport::default());
        let log = p.handle_command(PageCommand::LoadHtml { base_url: "https://page.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        Self { p, host, wake, log }
    }

    fn command(&mut self, cmd: PageCommand) {
        let ev = self.p.handle_command(cmd, &mut FixedTextMeasurer);
        self.log.extend(ev);
    }

    fn eval(&mut self, src: &str) -> String {
        let events = self.p.handle_command(PageCommand::EvalJs { id: 1, source: src.into() }, &mut FixedTextMeasurer);
        let mut out = None;
        for ev in events {
            match ev {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "JS threw: {value}\nsource:\n{src}");
                    out = Some(value);
                }
                ev => self.log.push(ev),
            }
        }
        out.expect("EvalResult missing")
    }

    fn poll(&mut self) {
        let ev = self.p.poll(&mut FixedTextMeasurer);
        self.log.extend(ev);
    }

    /// Turns the event loop until `expr` is true (waking on the runtime's wake calls).
    fn until(&mut self, expr: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.poll();
            if self.eval(expr) == "true" { return; }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {expr}; r = {}", self.eval("JSON.stringify(window.r)"));
            let _ = self.wake.recv_timeout(left.min(Duration::from_millis(10)));
        }
    }

    /// A few turns with no condition (time for frames, events and settles to flow).
    fn turns(&mut self, n: usize) {
        for _ in 0..n { self.poll(); std::thread::sleep(Duration::from_millis(2)); }
    }

    fn prompts(&self) -> Vec<(u64, bool, bool)> {
        self.log.iter().filter_map(|e| match e {
            RuntimeEvent::MediaPermissionPrompt { request_id, origin, audio, video } => {
                assert_eq!(origin, ORIGIN, "the prompt names the page's origin");
                Some((*request_id, *audio, *video))
            }
            _ => None,
        }).collect()
    }

    fn capture_states(&self) -> Vec<ActiveCaptureState> {
        self.log.iter().filter_map(|e| match e { RuntimeEvent::MediaCaptureStateChanged(s) => Some(*s), _ => None }).collect()
    }

    /// Every `PutVideoFrame` as (handle, width, height), and every `RemoveVideo` handle.
    fn video_ops(&self) -> (Vec<(VideoHandle, u32, u32)>, Vec<VideoHandle>) {
        let (mut put, mut removed) = (Vec::new(), Vec::new());
        for e in &self.log {
            match e {
                RuntimeEvent::Resource(ResourceOp::PutVideoFrame { handle, frame, .. }) => put.push((*handle, frame.width, frame.height)),
                RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle }) => removed.push(*handle),
                _ => {}
            }
        }
        (put, removed)
    }
}

const GUM: &str = "window.r = {}; navigator.mediaDevices.getUserMedia(OPTS).then(s => { window.s = s; r.res = 'ok'; }, e => { r.res = e.name; });";
fn gum(opts: &str) -> String { GUM.replace("OPTS", opts) }

#[test]
fn default_deny_rejects_get_user_media_without_host() {
    let cfg = RuntimeConfig::default();
    assert_eq!(cfg.media_device_policy, MediaDevicePolicy::DenyByDefault, "capture is deny-by-default");
    assert!(cfg.media_device_host.is_none() && !cfg.rtc_config.enable_webrtc, "no host and no WebRTC by default");

    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::default(), false, "<body></body>");
    assert_eq!(pg.eval("typeof RTCPeerConnection"), "undefined", "RTCPeerConnection is absent unless WebRTC is enabled");
    assert_eq!(pg.eval("typeof RTCDataChannel + typeof webkitRTCPeerConnection"), "undefinedundefined");
    assert_eq!(pg.eval("typeof navigator.mediaDevices.getUserMedia"), "function", "a secure page has mediaDevices");
    pg.eval(&gum("{video: true, audio: true}"));
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "NotAllowedError", "with no host getUserMedia rejects");
    assert!(pg.prompts().is_empty(), "no prompt without a host");
    assert!(pg.capture_states().is_empty(), "nothing was captured");

    // The enabled transport is independent of capture permission.
    let rtc = RtcPolicyConfig { enable_webrtc: true, webrtc_policy: makepad_web_runtime::WebRtcPolicy::PromptPerOrigin, ..RtcPolicyConfig::default() };
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, rtc, true, "<body></body>");
    assert_eq!(pg.eval("window.pc = new RTCPeerConnection(); pc.addTransceiver('video', {direction:'recvonly'}).direction"), "recvonly");
    assert_eq!(pg.eval("pc.createDataChannel('chat').readyState"), "connecting");
    assert!(pg.prompts().is_empty() && pg.host.0.perms.lock().unwrap().is_empty());
    assert_eq!(pg.host.0.live_handles(), 0);
    pg.eval("pc.close()");
}

#[test]
fn permission_prompt_allow_once_and_revoke_flow() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::default(), true, "<body></body>");
    pg.eval(&gum("{video: true, audio: true}"));
    pg.turns(3);
    let prompts = pg.prompts();
    assert_eq!(prompts.len(), 1, "one prompt per request");
    let (id, audio, video) = prompts[0];
    assert!(audio && video, "the prompt asks for both kinds");
    assert_eq!(pg.eval("String(r.res)"), "undefined", "the promise waits for the user's answer");
    assert_eq!(pg.host.0.live_handles(), 0, "nothing opens before the answer");

    pg.command(PageCommand::MediaPermissionDecision { request_id: id, audio: PermissionScope::AllowOnce, video: PermissionScope::AllowOnce });
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "ok");
    assert_eq!(pg.eval("s.getTracks().map(t => t.kind + ':' + t.readyState).sort().join()"), "audio:live,video:live");
    assert_eq!(pg.eval("s.active"), "true");
    assert_eq!(pg.host.0.live_handles(), 2, "camera and microphone opened");
    let st = pg.host.0.last_state();
    assert!(st.camera_active && st.mic_active, "the host was told the capture is live: {st:?}");
    assert!(pg.capture_states().last().is_some_and(|s| s.camera_active && s.mic_active), "MediaCaptureStateChanged reports it");
    assert!(pg.host.0.perms.lock().unwrap().is_empty(), "AllowOnce is not persisted per origin");

    pg.eval("r.ended = []; for (const t of s.getTracks()) t.onended = () => r.ended.push(t.kind);");
    pg.command(PageCommand::RevokeMediaCapture { camera: true, mic: true });
    pg.until("r.ended.length === 2");
    assert_eq!(pg.eval("s.getTracks().map(t => t.readyState).join()"), "ended,ended", "a revoke ends the tracks");
    assert_eq!(pg.eval("s.active"), "false");
    assert_eq!(pg.host.0.live_handles(), 0, "every capture handle was stopped");
    let st = pg.host.0.last_state();
    assert!(!st.camera_active && !st.mic_active, "the host was told the capture ended: {st:?}");
    assert!(pg.capture_states().last().is_some_and(|s| !s.camera_active && !s.mic_active), "MediaCaptureStateChanged reports the end");
    let perms = pg.host.0.perms.lock().unwrap().clone();
    assert_eq!(perms.get(&(ORIGIN.into(), MediaDeviceKind::VideoInput)), Some(&PermissionScope::Denied), "a revoke persists a denial");
    assert_eq!(perms.get(&(ORIGIN.into(), MediaDeviceKind::AudioInput)), Some(&PermissionScope::Denied));

    pg.eval(&gum("{video: true}"));
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "NotAllowedError", "after a revoke the origin is denied without a new prompt");
    assert_eq!(pg.prompts().len(), 1);
}

#[test]
fn enumerate_devices_redacts_before_grant_and_salts_after() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::default(), true, "<body></body>");
    let list = "window.r = {}; navigator.mediaDevices.enumerateDevices().then(ds => { r.list = ds.map(d => [d.kind, d.deviceId, d.label, d.groupId].join('|')).sort(); r.json = JSON.stringify(ds[0]); r.proto = ds[0] instanceof MediaDeviceInfo; });";
    pg.eval(list);
    pg.until("r.list !== undefined");
    assert_eq!(pg.eval("r.list.join()"), "audioinput|||,videoinput|||", "before a grant: one blank entry per kind");
    assert_eq!(pg.eval("r.proto"), "true");
    assert!(!pg.eval("r.json").contains("raw-"), "no raw id leaks through toJSON");

    pg.eval("window.dc = 0; navigator.mediaDevices.ondevicechange = () => dc++;");
    pg.command(PageCommand::MediaDevicesChanged);
    pg.turns(3);
    assert_eq!(pg.eval("dc"), "0", "devicechange does not fire before a grant");

    pg.eval(&gum("{video: true}"));
    pg.turns(2);
    let (id, audio, video) = pg.prompts()[0];
    assert!(video && !audio);
    pg.command(PageCommand::MediaPermissionDecision { request_id: id, audio: PermissionScope::Denied, video: PermissionScope::AllowOrigin });
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "ok");
    assert_eq!(pg.host.0.perms.lock().unwrap().get(&(ORIGIN.into(), MediaDeviceKind::VideoInput)), Some(&PermissionScope::AllowOrigin),
        "AllowOrigin persists with the host");

    pg.eval(list);
    pg.until("r.list !== undefined");
    let cam = pg.eval("r.list.find(l => l.startsWith('videoinput'))");
    let parts: Vec<&str> = cam.split('|').collect();
    assert_eq!(parts[2], "Test Camera", "after a grant the camera has its label");
    assert!(!parts[1].is_empty() && !parts[1].contains("raw"), "the device id is salted, not the raw id: {cam}");
    assert!(!parts[3].contains("raw"), "the group id is salted too: {cam}");
    assert!(!pg.eval("r.json").contains("raw-"), "no raw id leaks through toJSON");
    let first = parts[1].to_string();
    pg.eval(list);
    pg.until("r.list !== undefined");
    assert!(pg.eval("r.list.join()").contains(&first), "the salted id is stable within the origin");

    pg.command(PageCommand::MediaDevicesChanged);
    pg.until("dc === 1");

    // Script names a camera by its salted id; the host is asked for the raw one.
    pg.eval(&gum(&format!("{{video: {{deviceId: {{exact: '{first}'}}}}}}")));
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "ok");
    assert_eq!(pg.host.0.opened_ids.lock().unwrap().last().cloned().flatten().as_deref(), Some("raw-cam-1"), "the salted id resolves to the raw one");
}

#[test]
fn video_src_object_media_stream_emits_put_video_frame() {
    let html = "<body><video id=v autoplay muted></video></body>";
    let mut pg = Page::new(MediaDevicePolicy::AllowAllForTests, RtcPolicyConfig::default(), true, html);
    pg.eval("window.ev = []; for (const k of ['loadedmetadata', 'canplay', 'playing', 'resize', 'ended']) v.addEventListener(k, () => ev.push(k));");
    pg.eval(&gum("{video: true}"));
    pg.until("r.res === 'ok'");
    pg.eval("v.srcObject = s;");
    assert_eq!(pg.eval("v.srcObject === s"), "true", "srcObject returns the stream");
    pg.until("v.readyState === 4 && v.videoWidth === 640");
    pg.turns(3);
    assert_eq!(pg.eval("[v.videoWidth, v.videoHeight, v.paused, v.duration].join()"), "640,480,false,Infinity");
    assert_eq!(pg.eval("['loadedmetadata', 'canplay', 'playing', 'resize'].every(k => ev.includes(k))"), "true", "events: {}", pg.eval("ev.join()"));
    let (put, removed) = pg.video_ops();
    assert!(put.len() >= 2, "frames flow to the renderer: {put:?}");
    let handle = put[0].0;
    assert!(put.iter().all(|&(h, w, ht)| h == handle && (w, ht) == (640, 480)), "one handle, 640x480 frames: {put:?}");
    assert!(removed.is_empty());
    pg.log.extend(pg.p.advance_time(Duration::from_millis(100), true, &mut FixedTextMeasurer));
    assert_eq!(pg.eval("v.played.length === 1 && v.played.end(0) === v.currentTime"), "true");

    // `autoplay` counts when there is enough to play, not when the stream is set.
    pg.eval("window.late = document.createElement('video'); window.order = []; late.muted = true;
        for (const k of ['play', 'canplaythrough', 'playing']) late.addEventListener(k, () => order.push(k));
        late.srcObject = s; late.autoplay = true;");
    pg.until("order.includes('playing')");
    assert_eq!(pg.eval("order.join() + late.paused"), "canplaythrough,play,playingfalse");

    // A second element on the same stream shares the handle.
    pg.eval("window.w = document.createElement('video'); w.muted = true; document.body.appendChild(w); w.srcObject = s; w.play();");
    pg.until("w.readyState === 4");
    let count = pg.video_ops().0.len();
    pg.turns(3);
    assert!(pg.video_ops().0[count..].iter().all(|&(h, ..)| h == handle), "both elements show one handle");
    pg.eval("w.srcObject = null;");
    pg.turns(2);
    assert_eq!(pg.eval("[w.played.length, v.played.length].join()"), "0,1", "playback history belongs to each element");
    assert!(pg.video_ops().1.is_empty(), "the shared handle stays while another element shows it");

    // A disabled track shows one black frame and keeps its size.
    let before = pg.video_ops().0.len();
    pg.eval("s.getVideoTracks()[0].enabled = false;");
    pg.turns(6);
    let after: Vec<_> = pg.video_ops().0[before..].to_vec();
    assert_eq!(after.iter().filter(|&&(_, w, ht)| (w, ht) == (16, 16)).count(), 1, "one black frame: {after:?}");
    assert!(after.iter().all(|&(_, w, _)| w == 16 || w == 640), "{after:?}");
    assert_eq!(pg.eval("[v.videoWidth, v.videoHeight].join()"), "640,480", "a disabled track keeps its dimensions");

    let before = pg.video_ops().0.len();
    pg.eval("s.getVideoTracks()[0].enabled = true;");
    pg.turns(4);
    assert!(pg.video_ops().0[before..].iter().any(|&(_, w, _)| w == 640), "re-enabled frames flow again");

    pg.eval("s.getVideoTracks()[0].stop();");
    pg.until("ev.includes('ended')");
    pg.turns(3);
    assert_eq!(pg.video_ops().1, vec![handle], "RemoveVideo once, for the shared handle");
    assert_eq!(pg.eval("v.ended"), "true");
    assert_eq!(pg.host.0.live_handles(), 0, "stop() released the camera");
}

#[test]
fn peer_connection_counts_a_persisted_allow_origin_grant() {
    // The browser remembers "Always allow" across runs: after a reload the page's first
    // RTCPeerConnection must count it (and get the lifted ICE privacy) without a getUserMedia first.
    let rtc = RtcPolicyConfig { enable_webrtc: true, webrtc_policy: WebRtcPolicy::PromptPerOrigin, ..RtcPolicyConfig::default() };
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, rtc, true, "<body></body>");
    let try_pc = "(() => { try { window.pc = new RTCPeerConnection(); return 'ok'; } catch (e) { return e.name; } })()";
    assert_eq!(pg.eval(try_pc), "ok", "receive-only and data do not require a grant");
    pg.eval("pc.close()");
    pg.host.0.perms.lock().unwrap().insert((ORIGIN.into(), MediaDeviceKind::AudioInput), PermissionScope::Denied);
    assert_eq!(pg.eval(try_pc), "ok", "a microphone block does not prohibit transport");
    pg.eval(&gum("{audio:true}"));
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "NotAllowedError", "the microphone is still blocked");
    pg.eval("pc.close()");
    pg.host.0.perms.lock().unwrap().insert((ORIGIN.into(), MediaDeviceKind::VideoInput), PermissionScope::AllowOrigin);
    assert_eq!(pg.eval(try_pc), "ok", "a remembered camera grant opens WebRTC at once");
    assert_eq!(pg.eval("pc.connectionState"), "new");
    assert!(pg.prompts().is_empty(), "and nothing was asked");
}

#[test]
fn rtp_capabilities_are_what_media_capabilities_support() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::for_loopback_tests(), false, "<body></body>");
    assert_eq!(pg.eval("RTCRtpReceiver.getCapabilities('audio').codecs.map(c => [c.mimeType, c.clockRate, c.channels, c.sdpFmtpLine].join()).join('|')"),
        "audio/opus,48000,2,minptime=10;useinbandfec=1|audio/PCMU,8000,1,|audio/PCMA,8000,1,|audio/telephone-event,48000,1,|audio/telephone-event,8000,1,");
    let vp8 = makepad_web_rtc::video::vp8_available();
    let video = if vp8 { "video/H264,video/rtx,video/VP8" } else { "video/H264,video/rtx" };
    assert_eq!(pg.eval("[...new Set(RTCRtpSender.getCapabilities('video').codecs.map(c => c.mimeType))].join()"), video);
    assert_eq!(pg.eval("RTCRtpSender.getCapabilities('audio').headerExtensions.every(x => x.uri.startsWith('urn:'))"), "true");
    assert_eq!(pg.eval("String(RTCRtpSender.getCapabilities('data'))"), "null");
    pg.eval(r#"
        window.seen = [];
        const size = { width: 800, height: 600, bitrate: 3000, framerate: 24 }, caps = navigator.mediaCapabilities;
        const types = RTCRtpReceiver.getCapabilities('video').codecs.filter(c => c.sdpFmtpLine).map(c => c.mimeType + '; ' + c.sdpFmtpLine);
        Promise.all([
            ...[...types, 'video/VP8', 'video/VP9; profile-level="0"', 'video/webm; codecs="vp9"'].map(contentType => caps.decodingInfo({ type: 'webrtc', video: { contentType, ...size } })),
            caps.encodingInfo({ type: 'webrtc', audio: { contentType: 'audio/opus' } }),
            ...['2', '6', '4294967295.1'].map(channels => caps.decodingInfo({ type: 'webrtc', audio: { contentType: 'audio/opus', channels } })),
        ]).then(all => seen = all.map(r => r.supported));
    "#);
    pg.until("seen.length > 0");
    assert_eq!(pg.eval("seen.join()"), format!("true,true,true,true,{vp8},false,false,true,true,false,false"));
}

#[test]
fn js_loopback_peer_connection_and_data_channel() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::for_loopback_tests(), false, "<body></body>");
    assert_eq!(pg.eval("typeof RTCPeerConnection + typeof RTCDataChannel"), "functionfunction");
    pg.eval(r#"
        window.r = { msgs: [] };
        const a = new RTCPeerConnection(), b = new RTCPeerConnection();
        window.a = a; window.b = b;
        const peer = { a, b }, queue = { a: [], b: [] }, ready = { a: false, b: false };
        const send = (to, c) => ready[to] ? peer[to].addIceCandidate(c) : queue[to].push(c);
        const flush = k => { ready[k] = true; for (const c of queue[k]) peer[k].addIceCandidate(c); queue[k] = []; };
        a.onicecandidate = e => { if (e.candidate) send('b', e.candidate.toJSON()); };
        b.onicecandidate = e => { if (e.candidate) send('a', e.candidate); };
        const show = d => typeof d === 'string' ? d : Array.from(new Uint8Array(d)).join('.');
        const ca = a.createDataChannel('chat', { ordered: true });
        r.initial = ca.readyState + ':' + ca.label;
        ca.onopen = () => { r.aopen = true; ca.send('hello'); ca.send(new Uint8Array([1, 2, 3, 4])); };
        ca.onmessage = e => r.msgs.push('a:' + show(e.data));
        b.ondatachannel = e => {
            const cb = e.channel; window.cb = cb; r.label = cb.label + ':' + cb.readyState;
            cb.onmessage = m => {
                r.msgs.push('b:' + show(m.data));
                cb.send(typeof m.data === 'string' ? 'world' : new Uint8Array([4, 3, 2, 1]));
            };
        };
        (async () => {
            const offer = await a.createOffer(); await a.setLocalDescription(offer);
            await b.setRemoteDescription(offer); flush('b');
            const answer = await b.createAnswer(); await b.setLocalDescription(answer);
            await a.setRemoteDescription(answer); flush('a');
            r.sig = a.signalingState + ':' + b.signalingState + ':' + a.localDescription.type + ':' + b.localDescription.type;
        })().catch(e => r.err = e.name + ': ' + e.message);
    "#);
    assert_eq!(pg.eval("r.initial"), "connecting:chat");
    pg.until("r.msgs.length >= 4 || r.err !== undefined");
    assert_eq!(pg.eval("String(r.err)"), "undefined");
    assert_eq!(pg.eval("r.sig"), "stable:stable:offer:answer");
    assert_eq!(pg.eval("r.label"), "chat:open", "the remote side's channel arrives open");
    assert_eq!(pg.eval("r.msgs.slice().sort().join()"), "a:4.3.2.1,a:world,b:1.2.3.4,b:hello", "strings and bytes both ways");
    pg.until("a.connectionState === 'connected' && b.connectionState === 'connected'");

    // The transport refreshes its counters on a tick, so poll until they show the sends.
    pg.eval(r#"
        const tick = () => a.getStats().then(rep => {
            r.size = rep.size; r.types = [...rep.values()].map(s => s.type); r.dc = [...rep.values()].find(s => s.type === 'data-channel');
            if (!(r.dc && r.dc.messagesSent >= 2)) setTimeout(tick, 10);
        });
        tick();
    "#);
    pg.until("r.dc !== undefined && r.dc.messagesSent >= 2");
    assert!(pg.eval("r.size").parse::<u32>().unwrap() > 0, "getStats is not empty");
    assert_eq!(pg.eval("r.types.includes('transport') && r.types.includes('data-channel')"), "true", "types: {}", pg.eval("r.types.join()"));
    assert_eq!(pg.eval("r.dc.label + ':' + (r.dc.messagesSent >= 2)"), "chat:true");

    pg.eval("r.closed = 0; cb.onclose = () => r.closed++; a.close();");
    assert_eq!(pg.eval("a.connectionState + ':' + a.signalingState"), "closed:closed");
    pg.until("r.closed === 1 || b.connectionState !== 'connected'");
}

/// `connect(a, b)` exchanges descriptions; candidates follow as they are found.
const PAIR: &str = r#"
    window.r = {};
    window.pair = () => {
        const a = new RTCPeerConnection(), b = new RTCPeerConnection();
        for (const [from, to] of [[a, b], [b, a]]) {
            const held = [], add = c => to.remoteDescription ? to.addIceCandidate(c) : held.push(c);
            from.onicecandidate = e => add(e.candidate);
            to.addEventListener('signalingstatechange', () => { while (to.remoteDescription && held.length) add(held.shift()); });
        }
        return [a, b];
    };
    window.connect = async (a, b) => {
        await a.setLocalDescription(); await b.setRemoteDescription(a.localDescription);
        await b.setLocalDescription(); await a.setRemoteDescription(b.localDescription);
    };
"#;

#[test]
fn a_channel_of_the_peer_is_open_at_once_and_says_so_next() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::for_loopback_tests(), false, "<body></body>");
    pg.eval(PAIR);
    pg.eval(r#"
        r.log = [];
        const [a, b] = pair(); window.keep = [a, b];
        const kept = a.createDataChannel('kept');
        kept.binaryType = 'blob'; kept.binaryType = 'nonsense'; r.type = kept.binaryType;
        a.createDataChannel('shut').onclose = () => r.log.push('a closes');
        b.ondatachannel = ({ channel: c }) => {
            r.log.push(`${c.label} is ${c.readyState}`);
            Promise.resolve().then(() => r.log.push(`${c.label} then`));
            c.onopen = () => r.log.push(`${c.label} opens`);
            if (c.label === 'shut') c.close();
        };
        connect(a, b).catch(e => r.err = String(e));
    "#);
    pg.until("r.err !== undefined || r.log.includes('a closes') && r.log.includes('kept opens')");
    assert_eq!(pg.eval("r.log.filter(l => l !== 'a closes').join()"), "kept is open,kept then,kept opens,shut is open,shut then");
    assert_eq!(pg.eval("r.type + r.err"), "blobundefined");
}

#[test]
fn descriptions_transceivers_and_restarts_follow_the_engine() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::for_loopback_tests(), false, "<body></body>");
    pg.eval(PAIR);
    pg.eval(r#"
        (async () => {
            const [a, b] = pair(); window.keep = [a, b];
            r.trickle = [a.canTrickleIceCandidates];
            const t = a.addTransceiver('audio', { streams: [new MediaStream()] });
            const offer = await a.createOffer({ offerToReceiveVideo: true });
            r.lines = offer.sdp.match(/^m=\w+|^a=msid:\S{36} /gm).map(l => l.slice(0, 7)).join();
            r.order = [];
            a.onsignalingstatechange = () => r.order.push(a.signalingState);
            await a.setLocalDescription();
            r.order.push('settled');
            a.onsignalingstatechange = null;
            const origin = d => d.sdp.match(/^o=.*/m)[0];
            r.same = origin(a.pendingLocalDescription) === origin(offer) && a.currentLocalDescription === null;
            await b.setRemoteDescription(offer);
            r.trickle.push(b.canTrickleIceCandidates);
            await b.setLocalDescription({ type: 'pranswer' });
            r.states = [b.signalingState, b.pendingLocalDescription.type];
            await b.setLocalDescription();
            r.states.push(b.signalingState, b.currentLocalDescription.type, String(b.pendingLocalDescription));
            await a.setRemoteDescription(b.localDescription);
            t.stop();
            await connect(a, b);
            r.stopped = [a.getTransceivers().length, b.getTransceivers().length, t.mid, t.currentDirection, t.receiver.track.readyState].join();
            const ufrag = () => a.localDescription.sdp.match(/a=ice-ufrag:(\S+)/)[1], before = ufrag();
            const asked = new Promise(done => a.onnegotiationneeded = done);
            a.restartIce();
            await asked;
            await connect(a, b);
            r.restarted = ufrag() !== before;
        })().catch(e => r.err = String(e)).then(() => r.done = true);
    "#);
    pg.until("r.done");
    assert_eq!(pg.eval("String(r.err)"), "undefined");
    assert_eq!(pg.eval("r.lines"), "m=audio,a=msid:,m=video");
    assert_eq!(pg.eval("r.trickle.map(String).join()"), "null,true");
    assert_eq!(pg.eval("r.same"), "true", "the offer created last is the one applied");
    assert_eq!(pg.eval("r.order.join()"), "have-local-offer,settled", "events come before the promise they belong to");
    assert_eq!(pg.eval("r.states.join()"), "have-local-pranswer,pranswer,stable,answer,null");
    assert_eq!(pg.eval("r.stopped"), "1,1,,stopped,ended");
    assert_eq!(pg.eval("r.restarted"), "true");
}

#[test]
fn rtc_arguments_convert_and_errors_say_what_failed() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::for_loopback_tests(), false, "<body></body>");
    pg.eval(r#"
        window.pc = new RTCPeerConnection({ iceServers: [{ urls: 'stun:192.0.2.1' }], iceCandidatePoolSize: 2 });
        window.thrown = f => { try { f(); return 'none'; } catch (e) { return e.name; } };
    "#);
    assert_eq!(pg.eval("JSON.stringify(pc.getConfiguration().iceServers) + pc.getConfiguration().iceCandidatePoolSize"), "[{\"urls\":[\"stun:192.0.2.1\"]}]2");
    for (code, error) in [
        ("new MediaStream({ length: 1, get 0() { throw new RangeError() } })", "RangeError"),
        ("pc.setConfiguration({ iceServers: [{ get urls() { throw new RangeError() } }] })", "RangeError"),
        ("new RTCPeerConnection({ iceCandidatePoolSize: 256 })", "TypeError"), ("new RTCPeerConnection({ bundlePolicy: 'other' })", "TypeError"),
        ("new RTCPeerConnection({ iceServers: [{ urls: 'turn:192.0.2.1' }] })", "InvalidAccessError"),
        ("pc.setConfiguration({ bundlePolicy: 'max-bundle' })", "InvalidModificationError"), ("pc.createDataChannel('c', { maxRetransmits: -1 })", "TypeError"),
        ("pc.addTransceiver('audio', { sendEncodings: [{ scaleResolutionDownBy: NaN }] })", "TypeError"), ("new RTCIceCandidate({})", "TypeError"),
        ("new RTCSessionDescription({ type: 'other' })", "TypeError"), ("pc.addTrack({})", "TypeError"),
        ("pc.addTransceiver('audio').receiver.jitterBufferTarget = 4001", "RangeError"), ("pc.getReceivers()[0].jitterBufferTarget = NaN", "TypeError"),
        ("pc.getSenders()[0].dtmf.insertDTMF('1')", "InvalidStateError"), ("new RTCDTMFToneChangeEvent('tonechange', 1)", "TypeError"),
    ] { assert_eq!(pg.eval(&format!("thrown(() => {code})")), error, "{code}"); }
    assert_eq!(pg.eval("pc.getSenders()[0].dtmf === pc.getSenders()[0].dtmf && new RTCDTMFToneChangeEvent('tonechange', { tone: '7' }).tone"), "7");
    pg.eval(r#"
        pc.setRemoteDescription({ type: 'offer', sdp: 'v=0\r\nnonsense\r\n' }).catch(e => {
            window.kind = [e instanceof RTCError, e.name, e.errorDetail, e.sdpLineNumber, new RTCErrorEvent('error', { error: e }).error === e].join();
        });
        pc.createOffer(() => {}, 3).catch(e => window.legacy = e.name);
        pc.createOffer(o => window.offer = o.type, () => {});
    "#);
    pg.until("!!(window.kind && window.offer && window.legacy)");
    assert_eq!(pg.eval("kind"), "true,OperationError,sdp-syntax-error,2,true");
    assert_eq!(pg.eval("offer + legacy"), "offerTypeError");
}

#[test]
fn descriptions_and_transports_are_the_same_objects_while_they_last() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::for_loopback_tests(), false, "<body></body>");
    pg.eval(PAIR);
    pg.eval(r#"
        (async () => {
            const [a, b] = pair(); window.keep = [a, b];
            const sender = a.addTransceiver('audio').sender, channel = a.createDataChannel('c', { maxRetransmits: 3 });
            r.before = [sender.transport, a.sctp, channel.id].join();
            await a.setLocalDescription();
            const pending = a.pendingLocalDescription;
            r.same = [pending === a.localDescription];
            await b.setRemoteDescription(pending);
            await b.setLocalDescription();
            b.ondatachannel = e => r.remote = [e.channel.maxRetransmits, e.channel.maxPacketLifeTime, e.channel.id === channel.id].join();
            await a.setRemoteDescription(b.localDescription);
            r.same.push(a.currentLocalDescription === a.localDescription, a.pendingLocalDescription === null, a.sctp.transport === sender.transport);
            const dtls = sender.transport, ice = dtls.iceTransport;
            await new Promise(done => dtls.onstatechange = () => dtls.state === 'connected' && done());
            const p = sender.getParameters();
            r.connected = [ice.role, ice.getSelectedCandidatePair() === ice.getSelectedCandidatePair(), dtls.getRemoteCertificates().length, p.codecs[0].mimeType].join();
            const report = await a.getStats();
            r.stats = ['transport', 'local-candidate', 'candidate-pair', 'certificate'].every(t => [...report.values()].some(s => s.type === t));
        })().catch(e => r.err = String(e)).then(() => r.done = true);
    "#);
    pg.until("!!(r.done && (r.remote || r.err))");
    assert_eq!(pg.eval("String(r.err)"), "undefined");
    assert_eq!(pg.eval("r.before"), ",,", "nothing is there before a description");
    assert_eq!(pg.eval("r.same.join()"), "true,true,true,true");
    assert_eq!(pg.eval("r.connected"), "controlling,true,1,audio/opus");
    assert_eq!(pg.eval("r.stats + r.remote"), "true3,,true");
}

#[test]
fn navigation_tears_down_capture_and_peer_connections() {
    let mut pg = Page::new(MediaDevicePolicy::AllowAllForTests, RtcPolicyConfig::for_loopback_tests(), true, "<body><video id=v autoplay muted></video></body>");
    pg.eval(&gum("{video: true, audio: true}"));
    pg.until("r.res === 'ok'");
    pg.eval("v.srcObject = s; window.pc = new RTCPeerConnection(); pc.createDataChannel('x'); pc.createOffer().then(o => pc.setLocalDescription(o));");
    pg.until("v.readyState === 4 && pc.signalingState === 'have-local-offer'");
    assert_eq!(pg.host.0.live_handles(), 2);
    assert!(pg.host.0.last_state().camera_active);
    assert!(pg.p.next_wakeup().is_some(), "a live capture keeps the page turning");
    let handle = pg.video_ops().0[0].0;

    pg.command(PageCommand::LoadHtml { base_url: "https://page.test/next".into(), html: "<body>next</body>".into() });
    assert_eq!(pg.host.0.live_handles(), 0, "navigation stops every capture handle");
    let st = pg.host.0.last_state();
    assert!(!st.camera_active && !st.mic_active, "the host was told the capture ended: {st:?}");
    assert_eq!(pg.capture_states().last(), Some(&ActiveCaptureState::default()), "MediaCaptureStateChanged reports the end");
    assert!(pg.video_ops().1.contains(&handle), "the stream's video handle is removed");
    assert_eq!(pg.eval("typeof window.s + typeof window.pc"), "undefinedundefined", "the new document starts clean");
    pg.turns(3);
    assert_eq!(pg.host.0.live_handles(), 0);
}

#[test]
fn rtc_sender_replace_track_swaps_and_mutes_cleanly() {
    replace_video_track(false);
}

#[test]
fn rtc_vp8_preference_matches_the_platform() {
    if makepad_web_rtc::video::vp8_available() {
        replace_video_track(true);
    } else {
        let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::for_loopback_tests(), false, "<body></body>");
        assert_eq!(pg.eval(r#"
            const pc = new RTCPeerConnection();
            const t = pc.addTransceiver('video');
            try { t.setCodecPreferences([{mimeType:'video/VP8', clockRate:90000}]); 'accepted' } catch (e) { e.name }
        "#), "InvalidModificationError");
        pg.eval("pc.close()");
    }
}

fn replace_video_track(vp8: bool) {
    let mut pg = Page::new(MediaDevicePolicy::AllowAllForTests, RtcPolicyConfig::for_loopback_tests(), true,
        "<body><video id=v autoplay muted></video></body>");
    if vp8 { pg.eval("window.wantVp8 = true"); }
    pg.eval(r#"
        window.r = {};
        window.a = new RTCPeerConnection(); window.b = new RTCPeerConnection();
        const queue = [];
        a.onicecandidate = e => { if (e.candidate) {
            if (b.remoteDescription) b.addIceCandidate(e.candidate); else queue.push(e.candidate);
        }};
        const back = [];
        b.onicecandidate = e => { if (e.candidate) {
            if (a.remoteDescription) a.addIceCandidate(e.candidate); else back.push(e.candidate);
        }};
        b.ontrack = e => { if (e.track.kind === 'video') { v.srcObject = e.streams[0]; r.remote = e.streams.length; } };
        a.onconnectionstatechange = () => r.connection = a.connectionState;
        b.onconnectionstatechange = () => r.remoteConnection = b.connectionState;
        (async () => {
            const s = await navigator.mediaDevices.getUserMedia({video: {width:160, height:128}, audio:true});
            const other = await navigator.mediaDevices.getUserMedia({video: {width:320, height:192}});
            window.second = other.getVideoTracks()[0]; window.audioTrack = s.getAudioTracks()[0];
            window.tx = a.addTrack(s.getVideoTracks()[0], s);
            a.addTrack(audioTrack, s);
            if (window.wantVp8) {
                const transceiver = a.getTransceivers().find(t => t.sender === tx);
                const vp8 = RTCRtpSender.getCapabilities('video').codecs.find(c => c.mimeType === 'video/VP8');
                transceiver.setCodecPreferences([vp8]);
            }
            r.width = tx.track.getSettings().width;
            const offer = await a.createOffer(); await a.setLocalDescription(offer); await b.setRemoteDescription(offer);
            for (const c of queue) await b.addIceCandidate(c);
            const answer = await b.createAnswer(); await b.setLocalDescription(answer); await a.setRemoteDescription(answer);
            if (window.wantVp8) {
                r.vp8 = [offer, answer].every(d => d.sdp.includes('VP8/90000') && !d.sdp.includes('H264/90000'))
                    && tx.getParameters().codecs[0].mimeType === 'video/VP8';
            }
            for (const c of back) await a.addIceCandidate(c);
            const observe = async () => {
                const report = await a.getStats();
                r.packets = [...report.values()].filter(x => x.type === 'outbound-rtp').map(x => [x.kind, x.packetsSent]);
                if (!v.videoWidth || v.videoWidth !== 160) setTimeout(observe, 50);
            };
            observe();
        })().catch(e => r.error = String(e));
    "#);
    pg.until("v.videoWidth === 160 || r.error !== undefined");
    assert_eq!(pg.eval("String(r.error)"), "undefined");
    if vp8 { assert_eq!(pg.eval("r.vp8"), "true"); }
    assert!(pg.video_ops().0.iter().any(|&(_, w, h)| (w, h) == (160, 128)), "first camera decoded on the receiver");
    pg.eval(r#"
        (async () => {
            r.result = await tx.replaceTrack(null) === undefined && tx.track === null;
            const stats = async () => {
                const entries = [...(await a.getStats()).values()].filter(x => x.type === 'outbound-rtp');
                return kind => entries.find(x => x.kind === kind).packetsSent;
            };
            const nextSnapshot = async before => {
                let s = await stats();
                while (s('audio') === before('audio')) s = await stats();
                return s;
            };
            const afterMute = await nextSnapshot(await stats());
            const next = await nextSnapshot(afterMute);
            r.quiet = next('video') === afterMute('video');
            await tx.replaceTrack(second);
            try { await tx.replaceTrack(audioTrack); } catch (e) { r.mismatch = e.name; }
        })().catch(e => r.error = String(e));
    "#);
    pg.until("(v.videoWidth === 320 && r.mismatch !== undefined) || r.error !== undefined");
    assert_eq!(pg.eval("String(r.error)"), "undefined");
    assert_eq!(pg.eval("[r.result, r.quiet, tx.track === second, r.mismatch].join()"), "true,true,true,TypeError");
    assert!(pg.video_ops().0.iter().any(|&(_, w, h)| (w, h) == (320, 192)), "decoded a frame unique to the replacement camera");
    pg.eval("a.close(); b.close(); tx.replaceTrack(null).catch(e => r.closed = e.name);");
    pg.until("r.closed !== undefined");
    assert_eq!(pg.eval("r.closed"), "InvalidStateError");
}

#[test]
fn rtc_transceiver_direction_setter_updates_sdp_and_fires_negotiationneeded() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, RtcPolicyConfig::for_loopback_tests(), false, "<body></body>");
    pg.eval(r#"
        window.r = { property: 0, listener: 0 }; window.pc = new RTCPeerConnection();
        pc.onnegotiationneeded = () => r.property++;
        pc.addEventListener('negotiationneeded', () => r.listener++);
        window.tr = pc.addTransceiver('video');
    "#);
    pg.until("r.property === 1 && r.listener === 1");
    assert_eq!(pg.eval("tr.direction = 'recvonly'; tr.direction"), "recvonly");
    pg.eval("pc.createOffer().then(o => r.offer = o.sdp);");
    pg.until("r.offer !== undefined");
    let offer = pg.eval("r.offer");
    assert!(offer.lines().any(|line| line == "a=recvonly"), "unexpected offer SDP: {offer}");
    assert_eq!(pg.eval("try { tr.direction = 'stopped'; 'accepted' } catch (e) { e.name }"), "TypeError");
    assert_eq!(pg.eval("[r.property, r.listener, tr.direction].join()"), "1,1,recvonly", "one request stands until it is met");
    pg.eval(r#"
        (async () => {
            window.other = new RTCPeerConnection();
            other.addTransceiver('video');
            await other.setRemoteDescription({type:'offer', sdp:r.offer});
            const t = other.getTransceivers()[1];
            t.direction = 'sendonly';
            r.answer = (await other.createAnswer()).sdp;
        })();
    "#);
    pg.until("r.answer !== undefined");
    let answer = pg.eval("r.answer");
    assert!(answer.lines().any(|line| line == "a=sendonly"), "unexpected answer SDP: {answer}");
}

#[test]
fn rtc_open_local_capture_atomic_rollback_on_partial_failure() {
    let host = MockHost::default();
    host.0.fail_mic.store(true, Ordering::Release);
    let mut engine = makepad_web_rtc::RtcEngine::new(ORIGIN.into(), Default::default(),
        MediaDevicePolicy::AllowAllForTests, Some(Arc::new(host.clone())));
    let result = engine.open_local_capture(Some(Default::default()), Some(Default::default()), Arc::new(|| {}));
    assert!(matches!(result, Err(makepad_web_rtc::RtcError::NotReadableError(_))));
    assert_eq!(host.0.stops.lock().unwrap().len(), 1, "camera opened before the mic failed");
    assert_eq!(host.0.live_handles(), 0, "camera stopped before the error reached the caller");
    assert_eq!(engine.active_capture_state(), ActiveCaptureState::default(), "no partial stream in the registry");
    host.0.fail_mic.store(false, Ordering::Release);
    let stream = engine.open_local_capture(Some(Default::default()), Some(Default::default()), Arc::new(|| {})).unwrap();
    assert_eq!(stream.tracks().len(), 2, "subsequent capture succeeds");
    engine.shutdown_all();
    assert_eq!(host.0.live_handles(), 0);
}

#[test]
fn rtc_get_display_media_opt_in_gate_and_stream() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, Default::default(), true, "<body></body>");
    pg.host.set_origin_permission(ORIGIN, MediaDeviceKind::Display, PermissionScope::AllowOnce);
    pg.eval(r#"
        window.r = {}; window.share = opts => {
            r.res = undefined;
            navigator.mediaDevices.getDisplayMedia(opts).then(s => { window.s = s; r.res = 'ok'; }, e => r.res = e.name);
        };
        window.onkeydown = () => share();
        share();
    "#);
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "NotAllowedError");
    assert_eq!(pg.host.0.display_requests.load(Ordering::Relaxed), 0, "a grant still needs activation");
    pg.host.set_origin_permission(ORIGIN, MediaDeviceKind::Display, PermissionScope::Denied);
    let gesture = || PageCommand::Input(makepad_web_types::WebInputEvent::KeyDown {
        key: "a".into(), code: "KeyA".into(), shift: false, ctrl: false, alt: false, meta: false,
    });
    pg.host.set_origin_permission(ORIGIN, MediaDeviceKind::VideoInput, PermissionScope::AllowOrigin);
    pg.command(gesture());
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "NotAllowedError", "a camera grant cannot open a display");
    assert_eq!(pg.host.0.display_requests.load(Ordering::Relaxed), 0);
    pg.host.set_origin_permission(ORIGIN, MediaDeviceKind::Display, PermissionScope::AllowOnce);
    pg.command(gesture());
    pg.until("r.res === 'ok'");
    assert_eq!(pg.eval("[s instanceof MediaStream, s.getTracks().length, s.getTracks()[0].kind, s.getTracks()[0].readyState].join()"),
        "true,1,video,live");
    pg.eval("s.getTracks()[0].stop()");
    assert_eq!(pg.host.0.live_handles(), 0, "stop closes the display immediately");

    pg.eval("window.onkeydown = () => share({audio:true});");
    pg.command(gesture());
    pg.until("r.res === 'ok'");
    assert_eq!(pg.eval("s.getAudioTracks().length"), "1");
    pg.command(PageCommand::RevokeMediaCapture { camera: true, mic: false });
    assert_eq!(pg.host.cached_permission(ORIGIN, MediaDeviceKind::Display), Some(PermissionScope::Denied));
    assert_eq!(pg.host.0.live_handles(), 0, "display revocation also ends display audio");
    pg.command(gesture());
    pg.until("r.res === 'NotAllowedError'");
    pg.host.set_origin_permission(ORIGIN, MediaDeviceKind::Display, PermissionScope::AllowOnce);
    pg.command(gesture());
    pg.until("r.res === 'ok'");
    pg.command(PageCommand::LoadHtml { base_url: "http://insecure.test/".into(), html: "<body></body>".into() });
    assert_eq!(pg.host.0.live_handles(), 0, "navigation closes both display handles");
    assert_eq!(pg.eval("typeof navigator.mediaDevices"), "undefined");
}

#[test]
fn frame_display_uses_its_own_permission_and_revocation_clears_the_ledger() {
    let host = MockHost::default();
    let frame = "https://frame.test";
    let display = MediaDeviceKind::Display;
    host.set_origin_permission(ORIGIN, display, PermissionScope::Denied);
    host.set_origin_permission(frame, display, PermissionScope::AllowOnce);
    let mut engine = makepad_web_rtc::RtcEngine::new(ORIGIN.into(), Default::default(), MediaDevicePolicy::DenyByDefault, Some(Arc::new(host.clone())));
    engine.privacy_mut().record_grant(frame, display, PermissionScope::AllowOnce);
    let stream = engine.capture_for(frame).open_display_capture(Default::default(), None, Arc::new(|| {})).unwrap();
    assert_eq!(stream.tracks().len(), 1);
    assert!(engine.open_display_capture(Default::default(), None, Arc::new(|| {})).is_err());
    engine.privacy_mut().revoke_origin(frame, true, false);
    assert!(!engine.privacy().has_grant(frame, display));
    assert_eq!(host.0.display_requests.load(Ordering::Relaxed), 1);
}

#[test]
fn revoked_prompt_cannot_restore_an_old_grant() {
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, Default::default(), true, "<body></body>");
    pg.eval(&gum("{audio:true}"));
    pg.poll();
    let request_id = pg.prompts()[0].0;
    pg.command(PageCommand::RevokeMediaCapture { camera: false, mic: true });
    pg.command(PageCommand::MediaPermissionDecision { request_id, audio: PermissionScope::AllowOrigin, video: PermissionScope::Denied });
    pg.until("r.res !== undefined");
    assert_eq!(pg.eval("r.res"), "NotAllowedError");
    assert_eq!(pg.host.cached_permission(ORIGIN, MediaDeviceKind::AudioInput), Some(PermissionScope::Denied));
    assert_eq!(pg.host.0.live_handles(), 0);
}

#[test]
fn detached_frame_releases_peer_quota_even_with_a_live_wrapper() {
    let config = RtcPolicyConfig { max_peer_connections: 1, ..RtcPolicyConfig::for_loopback_tests() };
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, config, true,
        r#"<body><iframe id=f srcdoc="<script>parent.peer = new RTCPeerConnection()</script>"></iframe></body>"#);
    pg.until("!!window.peer");
    assert_eq!(pg.eval("peer.signalingState"), "stable");
    assert_eq!(pg.eval("try { new RTCPeerConnection(); 'made' } catch (e) { e.name }"), "QuotaExceededError");
    pg.eval("document.getElementById('f').remove()");
    pg.until("peer.signalingState === 'closed'");
    assert_eq!(pg.eval("new RTCPeerConnection().signalingState"), "stable");
}

#[test]
fn twenty_peers_signal_simulcast_without_capture() {
    let rtc = RtcPolicyConfig { enable_webrtc: true, webrtc_policy: WebRtcPolicy::PromptPerOrigin, max_peer_connections: 20, ..Default::default() };
    let mut pg = Page::new(MediaDevicePolicy::DenyByDefault, rtc, true, "<body></body>");
    pg.eval(r#"
        window.r = {};
        window.peers = Array.from({length:20}, () => new RTCPeerConnection());
        Promise.all(peers.map(async pc => {
            const v = pc.addTransceiver('video', {sendEncodings:[{rid:'l'}, {rid:'h'}]});
            const audio = pc.addTransceiver('audio', {direction:'recvonly'});
            const codecs = RTCRtpSender.getCapabilities('video').codecs;
            v.setCodecPreferences([codecs.find(c => c.mimeType === 'video/H264')]);
            const p = v.sender.getParameters();
            p.encodings[0].maxBitrate = 125000;
            await v.sender.setParameters(p);
            pc.createDataChannel('meeting');
            const desc = await pc.createOffer();
            return desc.sdp.includes('a=simulcast:send l;h') && desc.sdp.includes('m=application')
                && desc.sdp.includes(' transport-cc') && desc.sdp.includes('transport-wide-cc')
                && v.sender.getParameters().encodings[0].maxBitrate === 125000
                && v.receiver.getSynchronizationSources().length === 0 && v.sender.dtmf === null
                && !audio.sender.dtmf.canInsertDTMF && pc.sctp === null;
        })).then(xs => r.count = xs.filter(Boolean).length, e => r.error = String(e));
    "#);
    pg.until("r.count !== undefined || !!r.error");
    assert_eq!(pg.eval("String(r.error)"), "undefined");
    assert_eq!(pg.eval("r.count"), "20");
    assert_eq!(pg.eval("try { new RTCPeerConnection(); 'made' } catch (e) { e.name }"), "QuotaExceededError");
    assert_eq!(pg.eval("peers[0].close(); new RTCPeerConnection().connectionState"), "new");
    assert!(pg.prompts().is_empty() && pg.host.0.perms.lock().unwrap().is_empty());
    assert_eq!(pg.host.0.live_handles(), 0);
}

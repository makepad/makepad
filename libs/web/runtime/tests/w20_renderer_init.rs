#![forbid(unsafe_code)]

use makepad_web_net::{SocketWsTransport, Url};
use makepad_web_runtime::{
    site_wire::codec::{decode_broker_request, decode_renderer_init, encode_broker_request, encode_renderer_init,
        WIRE_KIND_RENDERER_INIT},
    AuthenticatedPeer, BrokerError, BrokerOp, BrowserContextId, BrowserServicesHandle, CapabilityBroker,
    CapabilityId, CapabilityLifetime, CapabilityScope, DocIncarnation, FrameId, ProcessIncarnation, RuntimeConfig,
    StorageGrant, TabHandle, WakeFn,
};
use makepad_web_types::{
    ai::*,
    media::{MediaCodecSupport, MediaDecodeBackend, MediaDecodeError, MediaDecoderSession},
    ActiveCaptureState, AudioCaptureHandle, AudioCaptureParams, ClipboardReadPolicy, LiveAudioOutputSink,
    MediaDeviceHost, MediaDeviceKind, MemoryClipboardHost, MockGpuBackend, PermissionScope, RawMediaDeviceInfo,
    VideoCaptureHandle, VideoCaptureParams, VideoHandle, WebAudioPolicy, WebGpuPolicy,
};
use std::sync::Arc;
use std::time::Duration;

struct Devices;

impl WebNnBackend for Devices {
    fn capabilities(&self, _: WebNnDeviceType) -> WebNnCapabilities { panic!("initialization queried WebNN") }
    fn create_context(&self, _: &str, _: WebNnDeviceType, _: u64) -> Result<u64, WebNnError> { unreachable!() }
    fn destroy_context(&self, _: u64) { unreachable!() }
    fn create_tensor(&self, _: u64, _: &WebNnTensorDesc) -> Result<u64, WebNnError> { unreachable!() }
    fn write_tensor(&self, _: u64, _: u64, _: &[u8]) -> Result<(), WebNnError> { unreachable!() }
    fn read_tensor(&self, _: u64, _: u64) -> Result<Vec<u8>, WebNnError> { unreachable!() }
    fn destroy_tensor(&self, _: u64, _: u64) { unreachable!() }
    fn compile_graph(&self, _: u64, _: &WebNnGraphIr) -> Result<u64, WebNnError> { unreachable!() }
    fn dispatch(&self, _: u64, _: u64, _: &[(String, u64)], _: &[(String, u64)])
        -> Result<WebNnDispatchStats, WebNnError> { unreachable!() }
    fn destroy_graph(&self, _: u64, _: u64) { unreachable!() }
}

impl WindowAiBackend for Devices {
    fn availability(&self, _: WindowAiTaskKind, _: &str) -> WindowAiAvailability { unreachable!() }
    fn create_session(&self, _: WindowAiSessionSpec) -> Result<u64, WindowAiError> { unreachable!() }
    fn prompt_stream(&self, _: u64, _: &str, _: &mut dyn FnMut(&str) -> bool)
        -> Result<WindowAiUsage, WindowAiError> { unreachable!() }
    fn cancel_session(&self, _: u64) { unreachable!() }
    fn destroy_session(&self, _: u64) { unreachable!() }
}

impl SpeechBackend for Devices {
    fn stt_available(&self) -> bool { unreachable!() }
    fn start_recognition(&self, _: SpeechRecogConfig) -> Result<u64, SpeechError> { unreachable!() }
    fn push_pcm_16k(&self, _: u64, _: &[f32]) -> Result<Vec<SpeechTranscriptEvent>, SpeechError> { unreachable!() }
    fn stop_recognition(&self, _: u64) -> Result<Vec<SpeechTranscriptEvent>, SpeechError> { unreachable!() }
    fn list_voices(&self) -> Vec<SpeechVoiceInfo> { unreachable!() }
    fn synthesize(&self, _: SpeechSynthRequest) -> Result<Vec<f32>, SpeechError> { unreachable!() }
}

impl MediaDecodeBackend for Devices {
    fn capabilities(&self) -> MediaCodecSupport { MediaCodecSupport::default() }
    fn create_session(&self, _: VideoHandle, _: WakeFn) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        Err(MediaDecodeError::Closed)
    }
}

impl MediaDeviceHost for Devices {
    fn enumerate_raw_devices(&self) -> Vec<RawMediaDeviceInfo> { Vec::new() }
    fn cached_permission(&self, _: &str, _: MediaDeviceKind) -> Option<PermissionScope> { None }
    fn set_origin_permission(&self, _: &str, _: MediaDeviceKind, _: PermissionScope) {}
    fn open_video_capture(&self, _: &VideoCaptureParams, _: WakeFn) -> Result<Box<dyn VideoCaptureHandle>, String> {
        panic!("initialization must not open a camera")
    }
    fn open_audio_capture(&self, _: &AudioCaptureParams, _: WakeFn) -> Result<Box<dyn AudioCaptureHandle>, String> {
        panic!("initialization must not open a microphone")
    }
    fn open_audio_output(&self) -> Option<Box<dyn LiveAudioOutputSink>> { None }
    fn on_capture_state_changed(&self, _: ActiveCaptureState) {}
}

#[test]
fn renderer_init_config_excludes_all_host_authority_and_roundtrips_wire() {
    let url = Url::parse("https://parent.test/").unwrap();
    let local = Arc::default();
    let grant = StorageGrant::for_document(&url, &url, Arc::clone(&local), Arc::default(), 8192).unwrap();
    let config = RuntimeConfig {
        allow_file_urls: true, allow_local_network: true,
        shared_storage: Some(local), storage_client: Some(grant.client()),
        shared_cookies: Some(Arc::default()), frame_responses: Some(Arc::default()),
        download_sink: Some(Arc::new(|_, _| true)), media_backend: Some(Arc::new(Devices)),
        web_nn: Some(Arc::new(Devices)), window_ai: Some(Arc::new(Devices)), speech: Some(Arc::new(Devices)),
        web_3d_permissions: Some(Arc::default()), gpu_backend: Some(Arc::new(MockGpuBackend::new())),
        broadcast_hub: Some(Arc::default()), port_hub: Some(Arc::default()), worker_quota: Some(Arc::default()),
        clipboard_host: Some(Arc::new(MemoryClipboardHost::default())), web_audio_permissions: Some(Arc::default()),
        media_device_host: Some(Arc::new(Devices)), ws_transport: Some(Arc::new(SocketWsTransport)),
        wake: Some(Arc::new(|| {})), jit_gate: Some(Arc::default()),
        web_gpu_policy: WebGpuPolicy::PromptPerOrigin, web_audio_policy: WebAudioPolicy::PromptPerOrigin,
        clipboard_read_policy: ClipboardReadPolicy::PromptPerOrigin, storage_quota_bytes: 8192,
        turn_time_budget: None, sync_xhr_timeout: Duration::new(2, 123), accept_language: "nl,en".into(),
        ..RuntimeConfig::safari_macos()
    };
    let init = config.renderer_init();
    let bytes = encode_renderer_init(&init).unwrap();
    assert_eq!(bytes[..4], [0x53, 3, WIRE_KIND_RENDERER_INIT, 0]);
    let decoded = decode_renderer_init(&bytes).unwrap();
    assert_eq!(decoded, init);
    let sandbox = RuntimeConfig::from_renderer_init(decoded);
    assert_eq!(sandbox.renderer_init(), init);
    let trusted = config.host_services().in_process(init);
    assert!(trusted.allow_file_urls && trusted.allow_local_network);
    assert!(!sandbox.allow_file_urls && !sandbox.allow_local_network);
    assert!(sandbox.storage_client.is_none() && sandbox.wake.is_none() && sandbox.jit_gate.is_none());
    assert!(!Arc::ptr_eq(&config.profile_id, &sandbox.profile_id));
    macro_rules! host_only {
        ($($field:ident),+) => {$(
            assert!(Arc::ptr_eq(config.$field.as_ref().unwrap(), trusted.$field.as_ref().unwrap()));
            assert!(sandbox.$field.is_none(), stringify!($field));
        )+};
    }
    host_only!(shared_cookies, shared_storage, frame_responses, download_sink, media_backend, web_3d_permissions,
        gpu_backend, broadcast_hub, port_hub, worker_quota, clipboard_host, web_audio_permissions, media_device_host,
        ws_transport, web_nn, window_ai, speech);
    // RuntimeConfig always owns private defaults for these stores.
    macro_rules! isolated {
        ($($field:ident),+) => {$(
            assert!(Arc::ptr_eq(&config.$field, &trusted.$field));
            assert!(!Arc::ptr_eq(&config.$field, &sandbox.$field));
        )+};
    }
    isolated!(shared_idb, shared_cache_storage, shared_sw_registry);
}

#[test]
fn web_tools_and_local_inference_grants_require_the_bound_document() {
    let broker = CapabilityBroker::new();
    let peer = AuthenticatedPeer { context_id: BrowserContextId(4), process_incarnation: ProcessIncarnation(7) };
    let (tab_id, frame_id, doc_incarnation) = (TabHandle(3), FrameId(9), DocIncarnation(17));
    let origin = Url::parse("https://parent.test/").unwrap().origin();
    let scopes = [
        CapabilityScope::WebMcpTool { tab_id, frame_id, doc_incarnation, origin: origin.clone(), name: "lookup".into() },
        CapabilityScope::WebNn { tab_id, frame_id, doc_incarnation, origin: origin.clone(), vram_quota_bytes: 4096 },
        CapabilityScope::WindowAi { tab_id, frame_id, doc_incarnation, origin, kind: WindowAiTaskKind::Prompt },
    ];
    let document = CapabilityLifetime::Document { frame_id, doc_incarnation };
    broker.bind_frame(peer.context_id, tab_id, frame_id).unwrap();
    let grants = scopes.map(|scope| {
        let stale = CapabilityLifetime::Document { frame_id, doc_incarnation: DocIncarnation(16) };
        for lifetime in [CapabilityLifetime::Context, CapabilityLifetime::Tab { tab_id }, stale] {
            assert!(matches!(broker.mint(peer, scope.clone(), lifetime), Err(BrokerError::ScopeViolation { .. })));
        }
        let grant = broker.mint(peer, scope.clone(), document).unwrap();
        broker.authorize(peer, grant.id, 0, |s| s == &scope).unwrap();
        grant.id
    });
    assert_eq!(broker.revoke_document(peer.context_id, frame_id, doc_incarnation), grants.len());
    for id in grants {
        assert_eq!(broker.authorize(peer, id, 0, |_| true), Err(BrokerError::Revoked(id)));
    }
}

#[test]
fn sandboxed_navigation_requires_a_grant_from_its_own_endpoint() {
    let broker = Arc::new(CapabilityBroker::new());
    let peer = AuthenticatedPeer { context_id: BrowserContextId(4), process_incarnation: ProcessIncarnation(7) };
    let frame_id = FrameId(9);
    let doc_incarnation = DocIncarnation(17);
    broker.bind_frame(peer.context_id, TabHandle(3), frame_id).unwrap();
    let origin = Url::parse("https://parent.test/").unwrap().origin();
    let access = |file| BrokerOp::Network { origin: origin.clone(), local: true, file };
    let grant = broker.mint(peer, CapabilityScope::Network {
        origin: origin.clone(), top_site: None, allow_local_network: true, allow_file_origin: false,
    }, CapabilityLifetime::Document { frame_id, doc_incarnation }).unwrap();
    let bytes = encode_broker_request(grant.id, &access(false)).unwrap();
    let (id, op) = decode_broker_request(&bytes).unwrap();
    assert_eq!((id, &op), (grant.id, &access(false)));
    let renderer = |peer| BrowserServicesHandle::for_sandboxed_renderer(Default::default(), broker.channel(peer));
    let own = renderer(peer);
    let other = renderer(AuthenticatedPeer { process_incarnation: ProcessIncarnation(8), ..peer });
    assert!(!own.config.allow_local_network && !own.config.allow_file_urls);
    assert_eq!(own.authorize(CapabilityId(0), op.clone()), Err(BrokerError::UnknownCapability(CapabilityId(0))));
    assert!(matches!(other.authorize(id, op.clone()), Err(BrokerError::PeerMismatch { .. })));
    assert!(matches!(own.authorize(id, access(true)), Err(BrokerError::ScopeViolation { .. })));
    assert_eq!(own.authorize(id, op.clone()), Ok(()));
    assert_eq!(broker.revoke_document(peer.context_id, frame_id, doc_incarnation), 1);
    assert_eq!(own.authorize(id, op), Err(BrokerError::Revoked(id)));
}

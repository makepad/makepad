#![forbid(unsafe_code)]

//! Pure-Rust, `#![forbid(unsafe_code)]`, strictly opt-in, privacy-hardened WebRTC &
//! MediaStream engine for Makepad's web browser.
//!
//! Uses pure-Rust `makepad_webrtc::dtls12` exclusively (never OpenSSL C FFI), enforces
//! SHA-256 SDP fingerprint pinning, SSRF/port-blocklist ICE filtering, outbound STUN pacing,
//! anti-fingerprinting `enumerateDevices()`, and guaranteed RAII capture teardown.

// Keep each WebIDL spelling beside its Rust variant.
macro_rules! rtc_enum {
    ($(#[$attr:meta])* $name:ident { $($(#[$tag:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$attr])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($(#[$tag])* $variant,)+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }
        }
    };
}

mod audio_codec;
mod candidate;
mod certificate;
pub mod datachannel;
pub mod media_pipe;
mod paths;
pub mod peer_conn;
pub mod peer_state;
pub mod privacy;
mod sdp;
pub mod stream;
use peer_conn::{configuration, stats, transceiver};
mod transport;
mod turn_tcp;
mod video_limits;
pub mod yuv;

#[cfg(feature = "video-codec")]
pub use makepad_video as video;
pub use candidate::{CandidateFields, CandidateInfo};
pub use certificate::RtcCertificate;
pub use datachannel::{
    DataChannelMeta, MAX_DATA_CHANNELS_PER_PC, MAX_DC_BUFFERED_BYTES,
    MAX_DC_MESSAGE_BYTES,
};
pub use peer_conn::{
    dtmf::ToneChange,
    operations::{Operation, OperationId, OperationResult},
    parameters::{
        RtpCodecParameters, RtpEncoding, RtpHeaderExtension, RtpParameters, SenderEncoding, TransceiverInit, MAX_ENCODINGS,
    },
    stats::{RtcStats, StatsSelector, StatsValue},
    transports::{CandidatePair, IceParameters, SctpTransportInfo, SynchronizationSource},
    RtcPeerConnection,
};
pub use peer_state::{
    BundlePolicy, DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState,
    DtlsFailure, DtlsTransportState, IceCandidateInit, IceConnectionState, IceGatheringState, IceServerConfig,
    IceTransportPolicy, OfferOptions, PeerConnectionState, RtcConfiguration, RtcEvent, RtcStatEntry,
    RtcStatsReport, RtpReceiver, RtpSender, RtpTransceiver, SctpTransportState, SdpType, SessionDescription,
    SignalingState, TransceiverDirection,
};
pub use privacy::{
    derive_ice_security_policy, filter_local_candidate, is_loopback_origin, is_secure_context,
    parse_and_validate_ice_server_url, parse_ice_server_url, sdp_contains_private_candidate_ip, validate_candidate_target,
    DevicePrivacyGuard, FilteredMediaDeviceInfo, IceServerScheme, IceUrlError, ParsedIceServer,
};
pub use sdp::{browser_rtp_capabilities, rtp_capabilities, supports_rtp_type, RtpCapabilities, RtpCodecCapability};
pub use stream::{
    LatestFrameSlot, LiveAudioTrackSource, LiveVideoTrackSource, MediaStream, MediaStreamTrack,
    TrackCapabilities, TrackConstraints, TrackId, TrackKind, TrackReadyState, TrackSettings, TrackSource,
};

use makepad_web_types::rtc::{
    ActiveCaptureState, AudioCaptureParams, MediaDeviceError, MediaDeviceHost, MediaDeviceKind, MediaDevicePolicy,
    PermissionScope, RtcPolicyConfig, VideoCaptureParams, WebRtcPolicy,
};
use std::{collections::HashMap, fmt, sync::Arc};

/// DOMException-aligned WebRTC & MediaDevices error kinds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RtcError {
    NotAllowedError(String),
    NotFoundError(String),
    NotReadableError(String),
    OverconstrainedError(String),
    SecurityError(String),
    InvalidStateError(String),
    InvalidModificationError(String),
    InvalidAccessError(String),
    InvalidCharacterError(String),
    QuotaExceededError(String),
    OperationError(String),
    SyntaxError(String),
    NotSupportedError(String),
    /// An `OperationError` that is an `RTCError` with the detail `sdp-syntax-error`. Lines count
    /// from 1.
    SdpSyntaxError { line: u32, message: String },
    /// A JavaScript `TypeError`, not a `DOMException`.
    TypeError(String),
    /// A JavaScript `RangeError`.
    RangeError(String),
}

impl RtcError {
    fn parts(&self) -> (&'static str, &str) {
        match self {
            Self::NotAllowedError(message) => ("NotAllowedError", message),
            Self::NotFoundError(message) => ("NotFoundError", message),
            Self::NotReadableError(message) => ("NotReadableError", message),
            Self::OverconstrainedError(message) => ("OverconstrainedError", message),
            Self::SecurityError(message) => ("SecurityError", message),
            Self::InvalidStateError(message) => ("InvalidStateError", message),
            Self::InvalidModificationError(message) => ("InvalidModificationError", message),
            Self::InvalidAccessError(message) => ("InvalidAccessError", message),
            Self::InvalidCharacterError(message) => ("InvalidCharacterError", message),
            Self::QuotaExceededError(message) => ("QuotaExceededError", message),
            Self::OperationError(message) => ("OperationError", message),
            Self::SyntaxError(message) => ("SyntaxError", message),
            Self::NotSupportedError(message) => ("NotSupportedError", message),
            Self::TypeError(message) => ("TypeError", message),
            Self::RangeError(message) => ("RangeError", message),
            Self::SdpSyntaxError { message, .. } => ("OperationError", message),
        }
    }

    pub fn dom_name(&self) -> &'static str {
        self.parts().0
    }

    /// What went wrong, without the name.
    pub fn message(&self) -> &str {
        self.parts().1
    }
}

impl fmt::Display for RtcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, message) = self.parts();
        write!(f, "{name}: {message}")
    }
}

impl std::error::Error for RtcError {}

/// One opening of a camera, microphone or display.
struct Capture {
    /// Unlike that of any other opening, also of the same device.
    incarnation: u64,
    permission: MediaDeviceKind,
    /// Shared with the tracks and their clones, which decide when it stops.
    source: TrackSource,
}

/// A capture that runs now, as its source tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureInfo {
    /// Unlike that of any other opening in this engine, also of the same device.
    pub incarnation: u64,
    /// Whose permission it was opened under: a display's sound is `Display`, not `AudioInput`.
    pub permission: MediaDeviceKind,
    pub kind: TrackKind,
    /// The track it was opened for and its clones, those that are live.
    pub live_tracks: u32,
}

/// Per-origin coordinator managing peer connections, resource quotas, device privacy,
/// and active local capture handles with deterministic RAII teardown on `Drop`.
pub struct RtcEngine {
    origin: String,
    rtc_policy: RtcPolicyConfig,
    media_policy: MediaDevicePolicy,
    host: Option<Arc<dyn MediaDeviceHost>>,
    privacy: DevicePrivacyGuard,
    peers: HashMap<u64, RtcPeerConnection>,
    captures: Vec<Capture>,
    track_registry: transceiver::TrackRegistry,
    next_pc_id: u64,
    next_capture: u64,
}

impl RtcEngine {
    pub fn new(
        origin: String,
        rtc_policy: RtcPolicyConfig,
        media_policy: MediaDevicePolicy,
        host: Option<Arc<dyn MediaDeviceHost>>,
    ) -> Self {
        Self {
            origin,
            rtc_policy,
            media_policy,
            host,
            privacy: DevicePrivacyGuard::new(),
            peers: HashMap::new(),
            captures: Vec::new(),
            track_registry: Default::default(),
            next_pc_id: 1,
            next_capture: 1,
        }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn rtc_policy(&self) -> &RtcPolicyConfig {
        &self.rtc_policy
    }

    pub fn privacy(&self) -> &DevicePrivacyGuard {
        &self.privacy
    }

    pub fn privacy_mut(&mut self) -> &mut DevicePrivacyGuard {
        &mut self.privacy
    }

    pub fn is_webrtc_allowed(&self) -> bool {
        self.rtc_policy.enable_webrtc && self.rtc_policy.webrtc_policy != WebRtcPolicy::Disabled
    }

    /// Creates a connection for the top-level document.
    pub fn create_peer_connection(
        &mut self,
        config: RtcConfiguration,
    ) -> Result<u64, RtcError> {
        self.create_peer_connection_for(&self.origin.clone(), config)
    }

    /// The calling document controls ICE address exposure. Opening a transport does
    /// not request a capture device, and a frame cannot borrow its parent's grants.
    pub fn create_peer_connection_for(&mut self, origin: &str, config: RtcConfiguration) -> Result<u64, RtcError> {
        if !self.is_webrtc_allowed() {
            return Err(RtcError::NotAllowedError(
                "WebRTC is disabled by default; explicit opt-in required".into(),
            ));
        }
        // A closed one answers script until `close_peer`, and counts no more.
        let open = self.peers.values().filter(|pc| pc.signaling_state() != SignalingState::Closed).count();
        if open >= self.rtc_policy.max_peer_connections {
            return Err(RtcError::QuotaExceededError(format!(
                "maximum concurrent RTCPeerConnections ({}) reached",
                self.rtc_policy.max_peer_connections
            )));
        }
        let has_grant = self.privacy.has_any_grant(origin);
        let mut pc = RtcPeerConnection::new(origin, config, self.rtc_policy.clone(), has_grant)?;
        pc.media_profile = sdp::MediaProfile::Browser;
        pc.track_registry = self.track_registry.clone();
        let id = self.next_pc_id;
        self.next_pc_id = self.next_pc_id.saturating_add(1);
        self.peers.insert(id, pc);
        Ok(id)
    }

    pub fn peer(&self, id: u64) -> Option<&RtcPeerConnection> {
        self.peers.get(&id)
    }

    pub fn peer_mut(&mut self, id: u64) -> Option<&mut RtcPeerConnection> {
        self.peers.get_mut(&id)
    }

    pub fn close_peer(&mut self, id: u64) {
        if let Some(mut pc) = self.peers.remove(&id) {
            pc.close();
        }
    }

    /// Anti-fingerprinting `enumerateDevices()` delegating to `DevicePrivacyGuard`.
    pub fn enumerate_devices(&mut self) -> Result<Vec<FilteredMediaDeviceInfo>, RtcError> {
        if !is_secure_context(&self.origin) && self.media_policy != MediaDevicePolicy::AllowAllForTests {
            return Err(RtcError::SecurityError("enumerateDevices requires a secure context".into()));
        }
        let mut raw = self.host.as_ref().map(|h| h.enumerate_raw_devices()).unwrap_or_default();
        raw.retain(|d| d.kind != MediaDeviceKind::Display);
        Ok(self.privacy.enumerate_devices_filtered(&self.origin, &raw))
    }

    pub fn capture_for<'a>(&'a mut self, origin: &'a str) -> CaptureRequest<'a> {
        CaptureRequest { engine: self, origin }
    }

    pub fn open_local_capture(
        &mut self,
        video: Option<VideoCaptureParams>,
        audio: Option<AudioCaptureParams>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<MediaStream, RtcError> {
        self.capture_for(&self.origin.clone()).open_local_capture(video, audio, wake)
    }

    pub fn open_display_capture(
        &mut self,
        video: VideoCaptureParams,
        audio: Option<AudioCaptureParams>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<MediaStream, RtcError> {
        self.capture_for(&self.origin.clone()).open_display_capture(video, audio, wake)
    }

    fn register_capture(&mut self, stream: MediaStream, permission: impl Fn(TrackKind) -> MediaDeviceKind) -> MediaStream {
        self.captures.retain(|c| !c.source.is_stopped());
        for track in stream.tracks() {
            self.track_registry.insert(track);
            self.captures.push(Capture {
                incarnation: self.next_capture,
                permission: permission(track.kind()),
                source: track.source().clone(),
            });
            self.next_capture += 1;
        }
        self.notify_capture_state();
        stream
    }

    pub fn grant_permission(&mut self, kind: MediaDeviceKind, scope: PermissionScope) {
        self.privacy.record_grant(&self.origin, kind, scope);
        if let Some(host) = &self.host {
            if scope == PermissionScope::AllowOrigin || scope == PermissionScope::Denied {
                host.set_origin_permission(&self.origin, kind, scope);
            }
        }
    }

    /// The captures that run now. A source runs until its last live track stops, whichever of the
    /// track it was opened for and the clones that is, or until it is revoked.
    pub fn captures(&self) -> impl Iterator<Item = CaptureInfo> + '_ {
        self.captures.iter().filter(|c| !c.source.is_stopped()).map(|c| CaptureInfo {
            incarnation: c.incarnation, permission: c.permission, kind: c.source.kind(), live_tracks: c.source.live_tracks(),
        })
    }

    pub fn active_capture_state(&self) -> ActiveCaptureState {
        let mut state = ActiveCaptureState::default();
        for c in self.captures() {
            let (active, tracks) = match c.kind {
                TrackKind::Video => (&mut state.camera_active, &mut state.active_video_tracks),
                TrackKind::Audio => (&mut state.mic_active, &mut state.active_audio_tracks),
            };
            *active = true;
            *tracks += c.live_tracks;
        }
        state
    }

    fn notify_capture_state(&self) {
        if let Some(host) = &self.host {
            host.on_capture_state_changed(self.active_capture_state());
        }
    }

    /// Immediately stops & revokes active camera/mic capture handles and clears grants.
    pub fn revoke_capture(&mut self, camera: bool, mic: bool) {
        self.privacy.revoke_origin(&self.origin, camera, mic);
        for c in &self.captures {
            if (camera && c.permission == MediaDeviceKind::Display) || match c.source.kind() { TrackKind::Video => camera, TrackKind::Audio => mic } {
                c.source.force_stop();
            }
        }
        self.captures.retain(|c| !c.source.is_stopped());
        self.notify_capture_state();
    }

    /// Deterministically closes all peer connections and stops every local hardware capture handle.
    pub fn shutdown_all(&mut self) {
        for (_, mut pc) in self.peers.drain() {
            pc.close();
        }
        for c in self.captures.drain(..) {
            c.source.force_stop();
        }
        self.notify_capture_state();
    }
}

impl Drop for RtcEngine {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

/// A request borrows the document's origin for both ledger and host permission checks.
pub struct CaptureRequest<'a> {
    engine: &'a mut RtcEngine,
    origin: &'a str,
}

impl CaptureRequest<'_> {
    /// Opens local hardware video/audio capture AFTER explicit permission grant, recording
    /// every opened source so `revoke_capture()` / `shutdown_all()` / `Drop` guarantees `stop()`.
    pub fn open_local_capture(
        self,
        video: Option<VideoCaptureParams>,
        audio: Option<AudioCaptureParams>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<MediaStream, RtcError> {
        if !is_secure_context(self.origin) && self.engine.media_policy != MediaDevicePolicy::AllowAllForTests {
            return Err(RtcError::SecurityError("getUserMedia requires a secure context".into()));
        }
        let Some(host) = self.engine.host.as_ref().cloned() else {
            return Err(RtcError::NotAllowedError("no media device host configured".into()));
        };
        let mut stream = MediaStream::new();
        if let Some(vp) = video {
            if self.engine.media_policy != MediaDevicePolicy::AllowAllForTests
                && !self.engine.privacy.has_grant(self.origin, MediaDeviceKind::VideoInput)
            {
                return Err(RtcError::NotAllowedError("camera permission not granted".into()));
            }
            let handle = host
                .open_video_capture(&vp, Arc::clone(&wake))
                .map_err(RtcError::NotReadableError)?;
            stream.add_track(MediaStreamTrack::captured_video("Camera", handle));
        }
        if let Some(ap) = audio {
            if self.engine.media_policy != MediaDevicePolicy::AllowAllForTests
                && !self.engine.privacy.has_grant(self.origin, MediaDeviceKind::AudioInput)
            {
                return Err(RtcError::NotAllowedError("microphone permission not granted".into()));
            }
            let handle = host
                .open_audio_capture(&ap, wake)
                .map_err(RtcError::NotReadableError)?;
            stream.add_track(MediaStreamTrack::captured_audio("Microphone", handle));
        }
        // Until both opens succeed the stream is the sole owner. Dropping it stops
        // every handle already opened, including on a later permission failure.
        Ok(self.engine.register_capture(stream, |kind| match kind {
            TrackKind::Video => MediaDeviceKind::VideoInput,
            TrackKind::Audio => MediaDeviceKind::AudioInput,
        }))
    }

    pub fn open_display_capture(
        self,
        video: VideoCaptureParams,
        audio: Option<AudioCaptureParams>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<MediaStream, RtcError> {
        if !is_secure_context(self.origin) {
            return Err(RtcError::NotAllowedError("display capture requires a secure context".into()));
        }
        let host = self.engine.host.as_ref().ok_or_else(|| RtcError::NotAllowedError("no display capture host".into()))?;
        if self.engine.media_policy != MediaDevicePolicy::AllowAllForTests {
            let kind = MediaDeviceKind::Display;
            let granted = host.cached_permission(self.origin, kind).map_or_else(
                || self.engine.privacy.has_grant(self.origin, kind), PermissionScope::is_granted);
            if !granted {
                return Err(RtcError::NotAllowedError("display capture permission not granted".into()));
            }
        }
        let capture = host.open_display_capture(&video, audio.as_ref(), wake).map_err(|error| match error {
            MediaDeviceError::NotAllowed => RtcError::NotAllowedError("display capture denied".into()),
            MediaDeviceError::NotReadable(reason) => RtcError::NotReadableError(reason),
        })?;
        let mut stream = MediaStream::new();
        stream.add_track(MediaStreamTrack::captured_video("Display", capture.video));
        if let Some(handle) = capture.audio {
            if audio.is_some() {
                stream.add_track(MediaStreamTrack::captured_audio("Display audio", handle));
            } else {
                handle.stop();
            }
        }
        Ok(self.engine.register_capture(stream, |_| MediaDeviceKind::Display))
    }
}

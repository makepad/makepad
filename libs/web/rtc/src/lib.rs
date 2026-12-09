#![forbid(unsafe_code)]

//! Pure-Rust, `#![forbid(unsafe_code)]`, strictly opt-in, privacy-hardened WebRTC &
//! MediaStream engine for Makepad's web browser.
//!
//! Uses pure-Rust `makepad_webrtc::dtls12` exclusively (never OpenSSL C FFI), enforces
//! SHA-256 SDP fingerprint pinning, SSRF/port-blocklist ICE filtering, outbound STUN pacing,
//! anti-fingerprinting `enumerateDevices()`, and guaranteed RAII capture teardown.

pub mod datachannel;
pub mod media_pipe;
pub mod peer_conn;
pub mod peer_state;
pub mod privacy;
pub mod stream;
use peer_conn::transceiver;
pub mod transport;
pub mod yuv;

pub use datachannel::{
    DataChannelCounters, DataChannelMeta, MAX_DATA_CHANNELS_PER_PC, MAX_DC_BUFFERED_BYTES,
    MAX_DC_MESSAGE_BYTES,
};
pub use peer_conn::RtcPeerConnection;
pub use peer_state::{
    BundlePolicy, DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState,
    DtlsTransportState, IceCandidateInit, IceConnectionState, IceGatheringState, IceServerConfig,
    IceTransportPolicy, PeerConnectionState, RtcConfiguration, RtcEvent, RtcStatEntry,
    RtcStatsReport, RtpReceiver, RtpSender, RtpTransceiver, SdpType, SessionDescription,
    SignalingState, TransceiverDirection,
};
pub use privacy::{
    derive_ice_security_policy, filter_local_candidate, is_loopback_origin, is_secure_context,
    parse_and_validate_ice_server_url, sdp_contains_private_candidate_ip, validate_candidate_target,
    DevicePrivacyGuard, FilteredMediaDeviceInfo, IceServerScheme, ParsedIceServer,
};
pub use stream::{
    LatestFrameSlot, LiveAudioTrackSource, LiveVideoTrackSource, MediaStream, MediaStreamTrack,
    TrackCapabilities, TrackConstraints, TrackId, TrackKind, TrackReadyState, TrackSettings,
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
    QuotaExceededError(String),
    OperationError(String),
}

impl RtcError {
    pub fn dom_name(&self) -> &'static str {
        match self {
            Self::NotAllowedError(_) => "NotAllowedError",
            Self::NotFoundError(_) => "NotFoundError",
            Self::NotReadableError(_) => "NotReadableError",
            Self::OverconstrainedError(_) => "OverconstrainedError",
            Self::SecurityError(_) => "SecurityError",
            Self::InvalidStateError(_) => "InvalidStateError",
            Self::InvalidModificationError(_) => "InvalidModificationError",
            Self::InvalidAccessError(_) => "InvalidAccessError",
            Self::QuotaExceededError(_) => "QuotaExceededError",
            Self::OperationError(_) => "OperationError",
        }
    }
}

impl fmt::Display for RtcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowedError(m)
            | Self::NotFoundError(m)
            | Self::NotReadableError(m)
            | Self::OverconstrainedError(m)
            | Self::SecurityError(m)
            | Self::InvalidStateError(m)
            | Self::InvalidModificationError(m)
            | Self::InvalidAccessError(m)
            | Self::QuotaExceededError(m)
            | Self::OperationError(m) => write!(f, "{}: {m}", self.dom_name()),
        }
    }
}

impl std::error::Error for RtcError {}

/// Per-origin coordinator managing peer connections, resource quotas, device privacy,
/// and active local capture handles with deterministic RAII teardown on `Drop`.
pub struct RtcEngine {
    origin: String,
    rtc_policy: RtcPolicyConfig,
    media_policy: MediaDevicePolicy,
    host: Option<Arc<dyn MediaDeviceHost>>,
    privacy: DevicePrivacyGuard,
    peers: HashMap<u64, RtcPeerConnection>,
    local_tracks: Vec<Arc<MediaStreamTrack>>,
    track_registry: transceiver::TrackRegistry,
    next_pc_id: u64,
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
            local_tracks: Vec::new(),
            track_registry: Default::default(),
            next_pc_id: 1,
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

    /// Creates a new `RtcPeerConnection`, enforcing opt-in policy and `max_peer_connections` (16).
    pub fn create_peer_connection(
        &mut self,
        config: RtcConfiguration,
    ) -> Result<u64, RtcError> {
        if !self.is_webrtc_allowed() {
            return Err(RtcError::NotAllowedError(
                "WebRTC is disabled by default; explicit opt-in required".into(),
            ));
        }
        // Reclaim closed peer connections before checking quota.
        self.peers
            .retain(|_, pc| pc.signaling_state() != SignalingState::Closed);
        if self.peers.len() >= self.rtc_policy.max_peer_connections {
            return Err(RtcError::QuotaExceededError(format!(
                "maximum concurrent RTCPeerConnections ({}) reached",
                self.rtc_policy.max_peer_connections
            )));
        }
        let has_grant = self.privacy.has_any_grant(&self.origin);
        let mut pc = RtcPeerConnection::new(&self.origin, config, self.rtc_policy.clone(), has_grant)?;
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

    /// Opens local hardware video/audio capture AFTER explicit permission grant, tracking
    /// every opened track so `revoke_capture()` / `shutdown_all()` / `Drop` guarantees `stop()`.
    pub fn open_local_capture(
        &mut self,
        video: Option<VideoCaptureParams>,
        audio: Option<AudioCaptureParams>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<MediaStream, RtcError> {
        if !is_secure_context(&self.origin) && self.media_policy != MediaDevicePolicy::AllowAllForTests {
            return Err(RtcError::SecurityError("getUserMedia requires a secure context".into()));
        }
        let Some(host) = self.host.as_ref().cloned() else {
            return Err(RtcError::NotAllowedError("no media device host configured".into()));
        };
        let mut stream = MediaStream::new();
        if let Some(vp) = video {
            if self.media_policy != MediaDevicePolicy::AllowAllForTests
                && !self.privacy.has_grant(&self.origin, MediaDeviceKind::VideoInput)
            {
                return Err(RtcError::NotAllowedError("camera permission not granted".into()));
            }
            let handle = host
                .open_video_capture(&vp, Arc::clone(&wake))
                .map_err(RtcError::NotReadableError)?;
            stream.add_track(MediaStreamTrack::captured_video("Camera", handle));
        }
        if let Some(ap) = audio {
            if self.media_policy != MediaDevicePolicy::AllowAllForTests
                && !self.privacy.has_grant(&self.origin, MediaDeviceKind::AudioInput)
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
        Ok(self.register_capture(stream))
    }

    pub fn open_display_capture(
        &mut self,
        video: VideoCaptureParams,
        audio: Option<AudioCaptureParams>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<MediaStream, RtcError> {
        if !is_secure_context(&self.origin) {
            return Err(RtcError::NotAllowedError("display capture requires a secure context".into()));
        }
        let host = self.host.as_ref().ok_or_else(|| RtcError::NotAllowedError("no display capture host".into()))?;
        if self.media_policy != MediaDevicePolicy::AllowAllForTests {
            let kind = MediaDeviceKind::Display;
            let granted = host.cached_permission(&self.origin, kind).map_or_else(
                || self.privacy.has_grant(&self.origin, kind), PermissionScope::is_granted);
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
        Ok(self.register_capture(stream))
    }

    fn register_capture(&mut self, stream: MediaStream) -> MediaStream {
        for track in stream.tracks() {
            self.track_registry.insert(track);
            self.local_tracks.push(Arc::clone(track));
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

    pub fn active_capture_state(&self) -> ActiveCaptureState {
        let mut state = ActiveCaptureState::default();
        for t in &self.local_tracks {
            if t.ready_state() == TrackReadyState::Live {
                match t.kind() {
                    TrackKind::Video => state.active_video_tracks += 1,
                    TrackKind::Audio => state.active_audio_tracks += 1,
                }
            }
        }
        state.camera_active = state.active_video_tracks > 0;
        state.mic_active = state.active_audio_tracks > 0;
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
        for t in &self.local_tracks {
            if (camera && t.kind() == TrackKind::Video) || (mic && t.kind() == TrackKind::Audio) {
                t.revoke_source();
            }
        }
        self.local_tracks
            .retain(|t| t.ready_state() == TrackReadyState::Live);
        self.notify_capture_state();
    }

    /// Deterministically closes all peer connections and stops every local hardware capture handle.
    pub fn shutdown_all(&mut self) {
        for (_, mut pc) in self.peers.drain() {
            pc.close();
        }
        for t in self.local_tracks.drain(..) {
            t.revoke_source();
        }
        self.notify_capture_state();
    }
}

impl Drop for RtcEngine {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

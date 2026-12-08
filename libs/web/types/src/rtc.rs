#![forbid(unsafe_code)]

use crate::media::VideoFrameSurface;
use std::sync::Arc;

/// Controls camera/microphone capture access (`navigator.mediaDevices.getUserMedia`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MediaDevicePolicy {
    /// Default: every `getUserMedia()` requires explicit user grant via the host UI.
    /// Headless runtimes without a `MediaDeviceHost` reject with `NotAllowedError`.
    #[default]
    DenyByDefault,
    /// Test-only / explicit embedded override (never default in `apps/browser`).
    AllowAllForTests,
}

/// Global opt-in policy controlling WebRTC (`RTCPeerConnection` / `RTCDataChannel`) exposure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebRtcPolicy {
    /// Default everywhere: WebRTC is disabled until explicitly opted in.
    #[default]
    Disabled,
    /// Disabled per origin until the user explicitly opts in via browser UI.
    PromptPerOrigin,
    /// Enabled for every origin (explicit CLI/env flag or test harness only).
    AllowAll,
}

/// Controls ICE candidate exposure to protect local network IP privacy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IcePrivacyPolicy {
    /// Default: hide raw LAN/host IPs before media permission is granted.
    /// Uses mDNS `<uuid>.local` (when LAN is allowed) or omits host candidates until grant.
    #[default]
    MdnsOrRelayUntilPermission,
    /// Emit only TURN relay candidates (matches `RTCIceTransportPolicy::Relay`).
    RelayOnly,
    /// Expose host + srflx + relay candidates (only after explicit permission or test opt-in).
    Full,
}

/// Policy and resource limits for WebRTC peer connections and media streams.
///
/// Strictly opt-in by default: `enable_webrtc` defaults to `false`, `webrtc_policy`
/// defaults to `WebRtcPolicy::Disabled`, and `allow_loopback_ice` defaults to `false`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtcPolicyConfig {
    /// Strictly opt-in: defaults to `false`.
    pub enable_webrtc: bool,
    /// Global WebRTC exposure policy: defaults to `WebRtcPolicy::Disabled`.
    pub webrtc_policy: WebRtcPolicy,
    /// ICE local IP privacy policy: defaults to `MdnsOrRelayUntilPermission`.
    pub ice_privacy: IcePrivacyPolicy,
    /// Allow loopback (`127.0.0.0/8`, `::1`) ICE targets (enable only for localhost/tests).
    pub allow_loopback_ice: bool,
    /// Allow RFC1918 / ULA private targets (disabled for public origins by default).
    pub allow_private_ice: bool,
    /// Maximum concurrent `RTCPeerConnection` instances per origin (default: 16).
    pub max_peer_connections: usize,
    /// Maximum `RTCDataChannel` instances per peer connection (default: 64).
    pub max_data_channels_per_pc: usize,
    /// Maximum `RTCRtpTransceiver` instances per peer connection (default: 32).
    pub max_transceivers_per_pc: usize,
    /// Maximum remote ICE candidates accepted per peer connection (default: 128).
    pub max_ice_candidates_per_pc: usize,
    /// Maximum configured `iceServers` entries per peer connection (default: 8).
    pub max_ice_servers: usize,
    /// Maximum SDP byte size accepted in `setLocalDescription`/`setRemoteDescription` (default: 256 KiB).
    pub max_sdp_bytes: usize,
}

impl Default for RtcPolicyConfig {
    fn default() -> Self {
        Self {
            enable_webrtc: false,
            webrtc_policy: WebRtcPolicy::Disabled,
            ice_privacy: IcePrivacyPolicy::MdnsOrRelayUntilPermission,
            allow_loopback_ice: false,
            allow_private_ice: false,
            max_peer_connections: 16,
            max_data_channels_per_pc: 64,
            max_transceivers_per_pc: 32,
            max_ice_candidates_per_pc: 128,
            max_ice_servers: 8,
            max_sdp_bytes: 262_144,
        }
    }
}

impl RtcPolicyConfig {
    /// Explicit configuration for local/headless integration tests with loopback UDP allowed.
    pub fn for_loopback_tests() -> Self {
        Self {
            enable_webrtc: true,
            webrtc_policy: WebRtcPolicy::AllowAll,
            ice_privacy: IcePrivacyPolicy::Full,
            allow_loopback_ice: true,
            allow_private_ice: false,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaDeviceKind {
    AudioInput,
    VideoInput,
    AudioOutput,
    /// A user-selected screen or window, never an enumerable device.
    Display,
}

/// Raw hardware device descriptor returned by the host BEFORE anti-fingerprinting filtering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawMediaDeviceInfo {
    pub raw_device_id: String,
    pub raw_group_id: String,
    pub kind: MediaDeviceKind,
    pub label: String,
    pub is_default: bool,
    pub capabilities: MediaDeviceCapabilities,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaDeviceCapabilities {
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
    pub max_fps: u32,
    /// Sample rate in Hz (48_000 for audio).
    pub sample_rate: u32,
    /// Channel count (1 or 2).
    pub channel_count: u8,
    /// True when OS VoiceProcessingIO or software AEC is available.
    pub echo_cancellation: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PermissionScope {
    Denied,
    /// Valid only for the current document / navigation; cleared on nav or revoke.
    AllowOnce,
    /// Persisted per-origin in profile until user revokes.
    AllowOrigin,
}

impl PermissionScope {
    pub fn is_granted(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowOrigin)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaAccessRequest {
    pub audio: bool,
    pub video: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActiveCaptureState {
    pub camera_active: bool,
    pub mic_active: bool,
    pub active_video_tracks: u32,
    pub active_audio_tracks: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoCaptureParams {
    pub raw_device_id: Option<String>,
    pub ideal_width: u32,
    pub ideal_height: u32,
    pub ideal_fps: u32,
    pub min_width: Option<u32>,
    pub max_width: Option<u32>,
    pub min_height: Option<u32>,
    pub max_height: Option<u32>,
}

impl Default for VideoCaptureParams {
    fn default() -> Self {
        Self {
            raw_device_id: None,
            ideal_width: 1280,
            ideal_height: 720,
            ideal_fps: 30,
            min_width: None,
            max_width: None,
            min_height: None,
            max_height: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioCaptureParams {
    pub raw_device_id: Option<String>,
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
    pub auto_gain_control: bool,
    pub channel_count: u8,
}

impl Default for AudioCaptureParams {
    fn default() -> Self {
        Self {
            raw_device_id: None,
            echo_cancellation: true,
            noise_suppression: true,
            auto_gain_control: true,
            channel_count: 1,
        }
    }
}

/// Delivered by host camera capture -> local `MediaStreamTrack` -> `<video>.srcObject` & H.264 encoder.
/// Tight-packed NV12 (`CpuNv12`) or GPU surface (`GpuBiplanarNv12`) consumable by `DrawWebNv12`.
#[derive(Clone, Debug)]
pub struct CapturedVideoFrame {
    pub surface: VideoFrameSurface,
    pub timestamp_us: u64,
}

/// Delivered by host mic capture (48 kHz mono or stereo interleaved f32, after AEC if enabled).
#[derive(Clone, Debug)]
pub struct CapturedAudioChunk {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u8,
    pub timestamp_us: u64,
}

/// Lock-free / bounded producer handle returned by `MediaDeviceHost::open_video_capture`.
/// Dropping the handle MUST decrement the host's hardware refcount and immediately close
/// the OS webcam stream when the count reaches 0.
pub trait VideoCaptureHandle: Send + Sync {
    /// Returns `(width, height, fps)`.
    fn actual_settings(&self) -> (u32, u32, u32);
    fn poll_latest_frame(&self) -> Option<CapturedVideoFrame>;
    fn apply_constraints(&self, params: &VideoCaptureParams) -> Result<(u32, u32, u32), String>;
    fn stop(&self);
}

/// Dropping MUST immediately decrement the host's mic refcount and stop OS audio input at 0.
pub trait AudioCaptureHandle: Send + Sync {
    /// Returns `(sample_rate, channels, aec_enabled)`.
    fn actual_settings(&self) -> (u32, u8, bool);
    fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>);
    fn stop(&self);
}

/// Remote audio track playback sink wired to `BrowserAudioMixer` (48 kHz stereo `VoiceHandle`).
pub trait LiveAudioOutputSink: Send + Sync {
    fn push_pcm_48k_stereo(&self, interleaved: &[f32]);
    fn set_volume(&self, gain: f32);
    fn set_muted(&self, muted: bool);
}

/// One host-selected display surface and any associated system audio.
pub struct DisplayCapture {
    pub video: Box<dyn VideoCaptureHandle>,
    pub audio: Option<Box<dyn AudioCaptureHandle>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MediaDeviceError {
    NotAllowed,
    NotReadable(String),
}

/// Host bridge implemented by `apps/browser` (and mockable in headless tests).
pub trait MediaDeviceHost: Send + Sync {
    /// Snapshot of currently connected OS cameras and microphones (never Loopback devices).
    fn enumerate_raw_devices(&self) -> Vec<RawMediaDeviceInfo>;

    /// Query cached per-origin decision (`AllowOrigin`), if any. Never blocks.
    fn cached_permission(&self, origin: &str, kind: MediaDeviceKind) -> Option<PermissionScope>;

    /// Persist or clear a per-origin decision made by the browser UI.
    fn set_origin_permission(&self, origin: &str, kind: MediaDeviceKind, scope: PermissionScope);

    /// Open hardware camera capture. Called ONLY after permission check succeeds.
    fn open_video_capture(
        &self,
        params: &VideoCaptureParams,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn VideoCaptureHandle>, String>;

    /// Open hardware microphone capture (with OS AEC or `libs/call::aec` fallback).
    fn open_audio_capture(
        &self,
        params: &AudioCaptureParams,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn AudioCaptureHandle>, String>;

    /// Select and open a display surface. Hosts without screen sharing deny the request.
    fn open_display_capture(
        &self,
        _video: &VideoCaptureParams,
        _audio: Option<&AudioCaptureParams>,
        _wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<DisplayCapture, MediaDeviceError> {
        Err(MediaDeviceError::NotAllowed)
    }

    /// Allocate a playback voice on `BrowserAudioMixer` for a remote WebRTC audio track.
    fn open_audio_output(&self) -> Option<Box<dyn LiveAudioOutputSink>>;

    /// Notify host chrome whenever active capture refcounts change on a tab.
    fn on_capture_state_changed(&self, state: ActiveCaptureState);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_types_rtc_policy_defaults_disabled() {
        assert_eq!(MediaDevicePolicy::default(), MediaDevicePolicy::DenyByDefault);
        assert_eq!(WebRtcPolicy::default(), WebRtcPolicy::Disabled);
        assert_eq!(
            IcePrivacyPolicy::default(),
            IcePrivacyPolicy::MdnsOrRelayUntilPermission
        );
        let cfg = RtcPolicyConfig::default();
        assert!(!cfg.enable_webrtc, "WebRTC must be strictly opt-in by default");
        assert_eq!(cfg.webrtc_policy, WebRtcPolicy::Disabled);
        assert!(!cfg.allow_loopback_ice);
        assert!(!cfg.allow_private_ice);
        assert_eq!(cfg.max_peer_connections, 16);
        assert_eq!(cfg.max_data_channels_per_pc, 64);
        assert_eq!(cfg.max_transceivers_per_pc, 32);
        assert_eq!(cfg.max_ice_candidates_per_pc, 128);
        assert_eq!(cfg.max_ice_servers, 8);
        assert_eq!(cfg.max_sdp_bytes, 262_144);
    }
}

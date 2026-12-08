//! JSEP `RTCPeerConnection` state machine types, transceiver/sender/receiver metadata,
//! rollback snapshots, `RTCStatsReport` records, and event bus enums.

use crate::stream::{MediaStreamTrack, TrackId, TrackKind};
use makepad_webrtc::sdp_jsep::{Direction, JsepSession, MediaKind};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalingState {
    Stable,
    HaveLocalOffer,
    HaveRemoteOffer,
    HaveLocalPranswer,
    HaveRemotePranswer,
    Closed,
}

impl SignalingState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::HaveLocalOffer => "have-local-offer",
            Self::HaveRemoteOffer => "have-remote-offer",
            Self::HaveLocalPranswer => "have-local-pranswer",
            Self::HaveRemotePranswer => "have-remote-pranswer",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceGatheringState {
    New,
    Gathering,
    Complete,
}

impl IceGatheringState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Gathering => "gathering",
            Self::Complete => "complete",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceConnectionState {
    New,
    Checking,
    Connected,
    Completed,
    Failed,
    Disconnected,
    Closed,
}

impl IceConnectionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Checking => "checking",
            Self::Connected => "connected",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Disconnected => "disconnected",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtlsTransportState {
    New,
    Connecting,
    Connected,
    Failed,
    Closed,
}

impl DtlsTransportState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Failed => "failed",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerConnectionState {
    New,
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

impl PeerConnectionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::Failed => "failed",
            Self::Closed => "closed",
        }
    }

    /// W3C WebRTC §4.4.1 combined `connectionState` derivation.
    pub fn derive(
        signaling: SignalingState,
        ice: IceConnectionState,
        dtls: DtlsTransportState,
    ) -> Self {
        if signaling == SignalingState::Closed {
            return Self::Closed;
        }
        if ice == IceConnectionState::Failed || dtls == DtlsTransportState::Failed {
            return Self::Failed;
        }
        if ice == IceConnectionState::Disconnected {
            return Self::Disconnected;
        }
        if matches!(ice, IceConnectionState::Connected | IceConnectionState::Completed)
            && dtls == DtlsTransportState::Connected
        {
            return Self::Connected;
        }
        if ice == IceConnectionState::Checking || dtls == DtlsTransportState::Connecting {
            return Self::Connecting;
        }
        Self::New
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdpType {
    Offer,
    Pranswer,
    Answer,
    Rollback,
}

impl SdpType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offer => "offer",
            Self::Pranswer => "pranswer",
            Self::Answer => "answer",
            Self::Rollback => "rollback",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionDescription {
    pub sdp_type: SdpType,
    pub sdp: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IceCandidateInit {
    pub candidate: String,
    pub sdp_mid: Option<String>,
    pub sdp_mline_index: Option<u16>,
    pub username_fragment: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IceServerConfig {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IceTransportPolicy {
    #[default]
    All,
    Relay,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BundlePolicy {
    #[default]
    Balanced,
    MaxCompat,
    MaxBundle,
}

#[derive(Clone, Debug, Default)]
pub struct RtcConfiguration {
    pub ice_servers: Vec<IceServerConfig>,
    pub ice_transport_policy: IceTransportPolicy,
    pub bundle_policy: BundlePolicy,
    pub ice_candidate_pool_size: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransceiverDirection {
    SendRecv,
    SendOnly,
    RecvOnly,
    Inactive,
    Stopped,
}

impl TransceiverDirection {
    pub fn to_sdp(self) -> Direction {
        match self {
            Self::SendRecv => Direction::SendRecv,
            Self::SendOnly => Direction::SendOnly,
            Self::RecvOnly => Direction::RecvOnly,
            Self::Inactive | Self::Stopped => Direction::Inactive,
        }
    }

    pub fn from_sdp(d: Direction) -> Self {
        match d {
            Direction::SendRecv => Self::SendRecv,
            Direction::SendOnly => Self::SendOnly,
            Direction::RecvOnly => Self::RecvOnly,
            Direction::Inactive => Self::Inactive,
        }
    }
}

#[derive(Clone)]
pub struct RtpSender {
    pub id: u64,
    pub kind: TrackKind,
    pub track: Option<Arc<MediaStreamTrack>>,
    pub stream_ids: Vec<String>,
    pub ssrc: u32,
    pub rtx_ssrc: Option<u32>,
}

#[derive(Clone)]
pub struct RtpReceiver {
    pub id: u64,
    pub kind: TrackKind,
    pub track: Arc<MediaStreamTrack>,
    pub remote_ssrc: Option<u32>,
    pub remote_rtx_ssrc: Option<u32>,
}

#[derive(Clone)]
pub struct RtpTransceiver {
    pub id: u64,
    pub mid: Option<String>,
    pub kind: TrackKind,
    pub direction: TransceiverDirection,
    pub current_direction: Option<TransceiverDirection>,
    pub sender: RtpSender,
    pub receiver: RtpReceiver,
    pub payload_type: u8,
    pub rtx_payload_type: Option<u8>,
    pub mid_ext_id: Option<u8>,
    pub stopped: bool,
    pub remote_track_announced: bool,
}

impl RtpTransceiver {
    pub fn media_kind(&self) -> MediaKind {
        match self.kind {
            TrackKind::Audio => MediaKind::Audio,
            TrackKind::Video => MediaKind::Video,
        }
    }
}

/// Snapshot captured before pending offer so RFC 8829 `rollback` restores cleanly.
#[derive(Clone)]
pub struct RollbackSnapshot {
    pub signaling_state: SignalingState,
    pub current_local: Option<(SessionDescription, JsepSession)>,
    pub current_remote: Option<(SessionDescription, JsepSession)>,
    pub transceivers: Vec<RtpTransceiver>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DataChannelId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataChannelState {
    Connecting,
    Open,
    Closing,
    Closed,
}

impl DataChannelState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Open => "open",
            Self::Closing => "closing",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DataChannelInit {
    pub ordered: bool,
    pub max_packet_life_time: Option<u16>,
    pub max_retransmits: Option<u16>,
    pub protocol: String,
    pub negotiated: bool,
    pub id: Option<u16>,
}

impl Default for DataChannelInit {
    fn default() -> Self {
        Self {
            ordered: true,
            max_packet_life_time: None,
            max_retransmits: None,
            protocol: String::new(),
            negotiated: false,
            id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataChannelPayload {
    Text(String),
    Binary(Vec<u8>),
}

impl DataChannelPayload {
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::Binary(b) => b.len(),
        }
    }
}

/// Non-blocking events emitted by `RtcPeerConnection::poll_events()`.
#[derive(Clone, Debug)]
pub enum RtcEvent {
    NegotiationNeeded,
    SignalingStateChange(SignalingState),
    IceGatheringStateChange(IceGatheringState),
    IceConnectionStateChange(IceConnectionState),
    ConnectionStateChange(PeerConnectionState),
    IceCandidate(Option<IceCandidateInit>),
    Track {
        transceiver_id: u64,
        mid: String,
        track_id: TrackId,
        stream_ids: Vec<String>,
    },
    DataChannelOpened {
        id: DataChannelId,
        label: String,
        protocol: String,
        stream_id: u16,
    },
    DataChannelState {
        id: DataChannelId,
        state: DataChannelState,
    },
    DataChannelMessage {
        id: DataChannelId,
        payload: DataChannelPayload,
    },
    DataChannelBufferedAmountLow {
        id: DataChannelId,
    },
}

#[derive(Clone, Debug)]
pub enum RtcStatEntry {
    InboundRtp {
        id: String,
        kind: TrackKind,
        ssrc: u32,
        packets_received: u64,
        packets_lost: u64,
        bytes_received: u64,
        frames_decoded: u64,
        keyframes_decoded: u64,
        jitter: f64,
    },
    OutboundRtp {
        id: String,
        kind: TrackKind,
        ssrc: u32,
        packets_sent: u64,
        bytes_sent: u64,
        frames_encoded: u64,
        keyframes_encoded: u64,
    },
    CandidatePair {
        id: String,
        state: String,
        nominated: bool,
        bytes_sent: u64,
        bytes_received: u64,
        current_round_trip_time: Option<f64>,
        available_outgoing_bitrate: Option<u64>,
    },
    Transport {
        id: String,
        dtls_state: DtlsTransportState,
        bytes_sent: u64,
        bytes_received: u64,
    },
    DataChannel {
        id: String,
        label: String,
        state: DataChannelState,
        messages_sent: u64,
        bytes_sent: u64,
        messages_received: u64,
        bytes_received: u64,
    },
}

#[derive(Clone, Debug, Default)]
pub struct RtcStatsReport {
    pub timestamp_ms: u64,
    pub entries: Vec<RtcStatEntry>,
}

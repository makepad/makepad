//! JSEP `RTCPeerConnection` state machine types, transceiver/sender/receiver metadata,
//! `RTCStatsReport` records, and event bus enums.

use crate::{
    certificate::RtcCertificate,
    peer_conn::dtmf::ToneBuffer,
    peer_conn::operations::{OperationId, OperationResult},
    peer_conn::parameters::{RtpParameters, SenderEncoding},
    sdp::RtpCodecCapability,
    stream::{MediaStreamTrack, TrackId, TrackKind},
    RtcError,
};
use makepad_webrtc::sdp_jsep::{Direction, MediaKind};
use std::sync::Arc;

rtc_enum! {
    SignalingState {
        Stable => "stable",
        HaveLocalOffer => "have-local-offer",
        HaveRemoteOffer => "have-remote-offer",
        HaveLocalPranswer => "have-local-pranswer",
        HaveRemotePranswer => "have-remote-pranswer",
        Closed => "closed",
    }
}

rtc_enum! {
    IceGatheringState {
        New => "new",
        Gathering => "gathering",
        Complete => "complete",
    }
}

rtc_enum! {
    IceConnectionState {
        New => "new",
        Checking => "checking",
        Connected => "connected",
        Completed => "completed",
        Failed => "failed",
        Disconnected => "disconnected",
        Closed => "closed",
    }
}

rtc_enum! {
    DtlsTransportState {
        New => "new",
        Connecting => "connecting",
        Connected => "connected",
        Failed => "failed",
        Closed => "closed",
    }
}

rtc_enum! {
    PeerConnectionState {
        New => "new",
        Connecting => "connecting",
        Connected => "connected",
        Disconnected => "disconnected",
        Failed => "failed",
        Closed => "closed",
    }
}

impl PeerConnectionState {
    /// W3C WebRTC §4.4.1 combined `connectionState` derivation.
    pub fn derive(
        signaling: SignalingState,
        ice: IceConnectionState,
        dtls: DtlsTransportState,
    ) -> Self {
        use {DtlsTransportState as Dtls, IceConnectionState as Ice};
        if signaling == SignalingState::Closed {
            return Self::Closed;
        }
        match (ice, dtls) {
            (Ice::Failed, _) | (_, Dtls::Failed) => Self::Failed,
            (Ice::Disconnected, _) => Self::Disconnected,
            (Ice::New | Ice::Closed, Dtls::New | Dtls::Closed) => Self::New,
            (Ice::Connected | Ice::Completed | Ice::Closed, Dtls::Connected | Dtls::Closed) => Self::Connected,
            _ => Self::Connecting,
        }
    }
}

rtc_enum! {
    SdpType {
        Offer => "offer",
        Pranswer => "pranswer",
        Answer => "answer",
        Rollback => "rollback",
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
    /// The first is used. Without any, the connection makes its own.
    pub certificates: Vec<RtcCertificate>,
    pub ice_servers: Vec<IceServerConfig>,
    pub ice_transport_policy: IceTransportPolicy,
    pub bundle_policy: BundlePolicy,
    pub ice_candidate_pool_size: u8,
}

/// `createOffer` options: the ICE restart flag and the legacy receive members, which work on the
/// transceivers before the offer is made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OfferOptions {
    pub ice_restart: bool,
    pub offer_to_receive_audio: Option<bool>,
    pub offer_to_receive_video: Option<bool>,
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
    /// The id descriptions give the sent track (`a=msid`). It outlives `replaceTrack`.
    pub msid_track: String,
    /// Its streams: one, or the layers of simulcast.
    pub encodings: Vec<SenderEncoding>,
    /// What `getParameters` gave script in this task, and whether the next task has no use for it.
    pub(crate) last_parameters: Option<RtpParameters>,
    pub(crate) parameters_spent: bool,
    pub(crate) tones: ToneBuffer,
}

#[derive(Clone)]
pub struct RtpReceiver {
    pub id: u64,
    pub kind: TrackKind,
    pub track: Arc<MediaStreamTrack>,
    /// The streams the peer has the track in. Script was told.
    pub stream_ids: Vec<String>,
    pub remote_ssrc: Option<u32>,
    pub remote_rtx_ssrc: Option<u32>,
    /// In ms.
    pub jitter_buffer_target: Option<f64>,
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
    pub codec_preferences: Vec<RtpCodecCapability>,
    /// Script stopped it, or its section is refused. While `current_direction` is not `Stopped` too,
    /// the peer is still to be told.
    pub stopped: bool,
    /// The remote side sends on this transceiver, and script was told.
    pub remote_track_announced: bool,
    /// Made by `addTrack`, or by the pending remote offer and then taken by `addTrack`: a remote
    /// offer may claim it ahead of others.
    pub by_add_track: bool,
    /// Made by the remote offer that is still pending: a rollback removes it.
    pub by_pending_offer: bool,
    /// It has been negotiated to send, so `addTrack` no longer takes it over.
    pub has_sent: bool,
}

impl RtpTransceiver {
    pub fn media_kind(&self) -> MediaKind {
        crate::sdp::media_kind(self.kind)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DataChannelId(pub u64);

rtc_enum! {
    DataChannelState {
        Connecting => "connecting",
        Open => "open",
        Closing => "closing",
        Closed => "closed",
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
    /// An empty candidate ends those of its section, and `None` those of all.
    IceCandidate(Option<IceCandidateInit>),
    Track {
        transceiver_id: u64,
        mid: String,
        track_id: TrackId,
        stream_ids: Vec<String>,
    },
    /// A remote track left these streams: each fires `removetrack`.
    TrackRemoved {
        transceiver_id: u64,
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
    /// Comes ahead of the `ConnectionStateChange` it leads to.
    DtlsStateChange(DtlsTransportState),
    /// The handshake or the connection failed. Comes after the state change to `Failed`.
    DtlsError(DtlsFailure),
    SctpStateChange(SctpTransportState),
    /// ICE took another path, which `RtcPeerConnection::selected_candidate_pair` tells.
    SelectedCandidatePairChange,
    /// W3C `icecandidateerror`.
    IceCandidateError {
        /// The local address the server was asked from, if script may know it.
        address: Option<String>,
        port: u16,
        url: String,
        error_code: u16,
        error_text: String,
    },
    /// An operation given to `RtcPeerConnection::chain` ended. Comes after the events it caused.
    OperationDone {
        id: OperationId,
        result: Result<OperationResult, RtcError>,
    },
}

rtc_enum! {
    /// W3C `RTCSctpTransportState`.
    #[derive(Default)]
    SctpTransportState {
        #[default]
        Connecting => "connecting",
        Connected => "connected",
        Closed => "closed",
    }
}

/// Why DTLS failed, as an `RTCError` tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtlsFailure {
    /// `fingerprint-failure`: the peer showed another certificate than its description names.
    Fingerprint,
    /// `dtls-failure`, with the fatal alert the peer sent.
    Dtls { received_alert: Option<u8> },
}

impl DtlsFailure {
    /// `RTCErrorDetailType`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fingerprint => "fingerprint-failure",
            Self::Dtls { .. } => "dtls-failure",
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_state_follows_the_w3c_table() {
        use {DtlsTransportState as Dtls, IceConnectionState as Ice, PeerConnectionState as State};
        let ice = [Ice::New, Ice::Checking, Ice::Connected, Ice::Completed, Ice::Disconnected, Ice::Failed, Ice::Closed];
        for (dtls, expected) in [
            (Dtls::New, [State::New, State::Connecting, State::Connecting, State::Connecting, State::Disconnected, State::Failed, State::New]),
            (Dtls::Connecting, [State::Connecting, State::Connecting, State::Connecting, State::Connecting, State::Disconnected, State::Failed, State::Connecting]),
            (Dtls::Connected, [State::Connecting, State::Connecting, State::Connected, State::Connected, State::Disconnected, State::Failed, State::Connected]),
            (Dtls::Closed, [State::New, State::Connecting, State::Connected, State::Connected, State::Disconnected, State::Failed, State::New]),
            (Dtls::Failed, [State::Failed; 7]),
        ] {
            assert_eq!(ice.map(|i| State::derive(SignalingState::Stable, i, dtls)), expected, "DTLS {dtls:?}");
            assert_eq!(ice.map(|i| State::derive(SignalingState::Closed, i, dtls)), [State::Closed; 7]);
        }
    }
}

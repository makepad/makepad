//! `RtcPeerConnection`: senders, receivers and data channels, the events script polls, and
//! strictly opt-in / SSRF-hardened construction. Offers and answers are in `jsep`.
//!
//! All of it runs on the caller's thread and never waits: commands to the transport thread queue
//! when it is behind, and `poll_events` takes what the transport has to say.

#[path = "configuration.rs"]
pub(crate) mod configuration;
#[path = "dtmf.rs"]
pub(crate) mod dtmf;
#[path = "jsep.rs"]
mod jsep;
#[path = "operations.rs"]
pub(crate) mod operations;
#[path = "parameters.rs"]
pub(crate) mod parameters;
#[path = "stats.rs"]
pub(crate) mod stats;
#[path = "transceiver.rs"]
pub(crate) mod transceiver;
#[path = "transports.rs"]
pub(crate) mod transports;

use crate::{
    certificate::RtcCertificate,
    datachannel::{DataChannelMeta, MAX_DC_BUFFERED_BYTES, MAX_DC_MESSAGE_BYTES},
    peer_state::{
        DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState, DtlsTransportState,
        IceCandidateInit, IceConnectionState, IceGatheringState, IceTransportPolicy,
        PeerConnectionState, RtcConfiguration, RtcEvent, RtpReceiver, RtpSender,
        RtpTransceiver, SctpTransportState, SdpType, SessionDescription, SignalingState, TransceiverDirection,
    },
    paths::LocalCandidate,
    privacy::derive_ice_security_policy,
    sdp::{self, IceCredentials},
    stream::{uuid_v4, LiveAudioTrackSource, LiveVideoTrackSource, MediaStreamTrack, TrackKind},
    transport::{TransportCmd, TransportEvent, TransportHandle, TransportInit},
    RtcError,
};
use configuration::GatheringPolicy;
use jsep::{Descriptions, OfferSlot};
use makepad_lock_free::Reader;
use makepad_network::tls::os_random;
use makepad_web_types::rtc::{IcePrivacyPolicy, RtcPolicyConfig, WebRtcPolicy};
use makepad_webrtc::{
    dtls12::Fingerprints,
    ice_full::{IceCandidate, IceRole, IceSecurityPolicy},
};
use operations::Operations;
use parameters::{initial_encodings, SenderEncoding};
use stats::TransportStats;
use transports::Sctp;
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet, VecDeque},
    sync::Arc,
};

/// Streams 0..1024, the count browsers negotiate.
const MAX_DATA_STREAMS: u16 = 1024;
/// RFC 8489 section 14.3: shorter than 509 bytes on the wire; script may pass exactly 509.
const MAX_TURN_USERNAME: usize = 509;

/// Drops what a list says again.
fn keep_first(ids: &mut Vec<String>) {
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = os_random(&mut b);
    u32::from_be_bytes(b).max(1)
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    let _ = os_random(&mut b);
    u64::from_be_bytes(b).max(1)
}

pub struct RtcPeerConnection {
    pub(crate) media_profile: sdp::MediaProfile,
    policy: RtcPolicyConfig,
    ice_security: IceSecurityPolicy,
    /// Whether local addresses are kept from script.
    hide_addresses: bool,
    configuration: RtcConfiguration,
    gathering: GatheringPolicy,
    /// `gathering` changed: the next offer starts another ICE generation.
    regather: bool,
    session_id: u64,
    session_version: u64,
    /// The running ICE generation, and the one a restart will switch to once it is negotiated.
    ice: IceCredentials,
    next_ice: Option<IceCredentials>,
    certificate: RtcCertificate,
    /// Of each certificate, the one that is shown first.
    local_fingerprints: Vec<[u8; 32]>,
    cname: String,
    signaling_state: SignalingState,
    ice_gathering_state: IceGatheringState,
    ice_connection_state: IceConnectionState,
    dtls_state: DtlsTransportState,
    connection_state: PeerConnectionState,
    descriptions: Descriptions,
    /// What each section of the last created offer stands for.
    last_offer: Option<Vec<OfferSlot>>,
    /// What `createOffer` or `createAnswer` gave script last.
    last_created: Option<SessionDescription>,
    operations: Operations,
    /// The transceivers as the last stable state had them, while an offer is pending.
    rollback: Option<Vec<RtpTransceiver>>,
    transceivers: Vec<RtpTransceiver>,
    /// Transceivers that left the connection. Script may still hold them.
    removed: Vec<RtpTransceiver>,
    /// Remote tracks that end at the next poll: script sees them live until then.
    ending: Vec<Arc<MediaStreamTrack>>,
    pub(crate) track_registry: transceiver::TrackRegistry,
    data_channels: BTreeMap<DataChannelId, DataChannelMeta>,
    /// A data channel section is wanted by `createDataChannel`, or exists.
    wants_data_section: bool,
    sctp: Sctp,
    local_candidates: Vec<LocalCandidate>,
    /// The ICE generation candidates were last gathered for.
    gathered: Option<String>,
    /// Numbers the gatherings, so that what an abandoned one still finds is not taken for news.
    gathering_round: u32,
    remote_candidates_count: usize,
    /// The remote ICE generation the transport checks against.
    remote_ufrag: Option<String>,
    /// Remote candidates (`None` ends them) of a generation that is not negotiated yet.
    held_candidates: Vec<Option<IceCandidate>>,
    /// Our DTLS role and the certificate we hold the peer to. The first answer fixes them, and
    /// another certificate, which takes an ICE restart, starts over.
    dtls_client: Option<bool>,
    /// What the descriptions make this side. The peer may know better.
    ice_role: Option<IceRole>,
    remote_fingerprints: Fingerprints,
    next_id: u64,
    next_mid_num: u64,
    events: VecDeque<RtcEvent>,
    /// What the transport said that has to wait for the next batch of events.
    incoming: VecDeque<TransportEvent>,
    transport: Option<TransportHandle>,
    transport_stats: RefCell<Reader<TransportStats>>,
}

impl RtcPeerConnection {
    pub fn new(
        origin: &str,
        config: RtcConfiguration,
        policy: RtcPolicyConfig,
        has_media_grant: bool,
    ) -> Result<Self, RtcError> {
        if !policy.enable_webrtc || policy.webrtc_policy == WebRtcPolicy::Disabled {
            return Err(RtcError::NotAllowedError(
                "RTCPeerConnection is disabled by default; explicit opt-in required".into(),
            ));
        }
        let ice_security = derive_ice_security_policy(&policy, origin, has_media_grant);
        let gathering = GatheringPolicy::new(&config, &ice_security, &policy)?;
        let certificate = configuration::certificate(&config)?;
        let mut local_fingerprints = vec![certificate.fingerprint()];
        local_fingerprints.extend(config.certificates.iter().skip(1).map(RtcCertificate::fingerprint));
        let cname = sdp::ice_chars(16);
        let ice = IceCredentials::generate();
        let hide_addresses = policy.ice_privacy != IcePrivacyPolicy::Full && !has_media_grant;
        let (transport, transport_stats) = TransportHandle::spawn(TransportInit {
            max_channels: policy.max_data_channels_per_pc,
            local_ufrag: ice.ufrag.clone(),
            local_pwd: ice.pwd.clone(),
            tie_breaker: random_u64(),
            identity: certificate.identity(),
            cname: cname.clone(),
            ice_security,
            ice_privacy: policy.ice_privacy,
            has_media_grant,
            relay_only: gathering.relay_only,
        })
        .map_err(RtcError::OperationError)?;

        Ok(Self {
            media_profile: sdp::MediaProfile::Baseline, policy, ice_security, hide_addresses, configuration: config, gathering, regather: false,
            session_id: random_u64() & 0x7fff_ffff_ffff_ffff, session_version: 2,
            ice, next_ice: None, certificate, local_fingerprints, cname,
            signaling_state: SignalingState::Stable, ice_gathering_state: IceGatheringState::New,
            ice_connection_state: IceConnectionState::New, dtls_state: DtlsTransportState::New,
            connection_state: PeerConnectionState::New,
            descriptions: Descriptions::default(), last_offer: None, last_created: None,
            operations: Operations::default(), rollback: None,
            transceivers: Vec::new(), removed: Vec::new(), ending: Vec::new(), track_registry: Default::default(),
            data_channels: BTreeMap::new(), wants_data_section: false, sctp: Sctp::default(),
            local_candidates: Vec::new(), gathered: None, gathering_round: 0, remote_candidates_count: 0,
            remote_ufrag: None, held_candidates: Vec::new(), dtls_client: None, ice_role: None,
            remote_fingerprints: Fingerprints::default(),
            next_id: 1, next_mid_num: 0, events: VecDeque::new(), incoming: VecDeque::new(),
            transport: Some(transport), transport_stats: RefCell::new(transport_stats),
        })
    }

    pub fn signaling_state(&self) -> SignalingState { self.signaling_state }
    pub fn ice_gathering_state(&self) -> IceGatheringState { self.ice_gathering_state }
    pub fn ice_connection_state(&self) -> IceConnectionState { self.ice_connection_state }
    pub fn connection_state(&self) -> PeerConnectionState { self.connection_state }

    /// W3C `pc.getTransceivers()`.
    pub fn transceivers(&self) -> &[RtpTransceiver] { &self.transceivers }

    /// Transceivers a stop or a rollback took out of the connection, for the objects script still
    /// holds: stopped, and without a mid.
    pub fn removed_transceivers(&self) -> &[RtpTransceiver] { &self.removed }

    pub fn track_by_id(&self, track_id: crate::stream::TrackId) -> Option<Arc<MediaStreamTrack>> {
        for t in self.transceivers.iter().chain(&self.removed) {
            if t.receiver.track.id() == track_id {
                return Some(Arc::clone(&t.receiver.track));
            }
            if let Some(st) = &t.sender.track {
                if st.id() == track_id {
                    return Some(Arc::clone(st));
                }
            }
        }
        None
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Every command the transport thread has not taken yet stays in order behind this one.
    fn command(&mut self, cmd: impl Into<Option<TransportCmd>>) {
        if let Some(t) = &mut self.transport { t.send(cmd); }
    }

    fn ensure_open(&self) -> Result<(), RtcError> {
        if self.signaling_state == SignalingState::Closed {
            return Err(RtcError::InvalidStateError("RTCPeerConnection is closed".into()));
        }
        Ok(())
    }

    fn make_transceiver(
        &mut self,
        kind: TrackKind,
        direction: TransceiverDirection,
        mid: Option<String>,
        track: Option<Arc<MediaStreamTrack>>,
        stream_ids: Vec<String>,
    ) -> Result<usize, RtcError> {
        if self.transceivers.iter().filter(|t| !t.stopped).count() >= self.policy.max_transceivers_per_pc {
            return Err(RtcError::QuotaExceededError(format!(
                "transceiver cap ({}) exceeded",
                self.policy.max_transceivers_per_pc
            )));
        }
        let id = self.alloc_id();
        let sender_id = self.alloc_id();
        let receiver_id = self.alloc_id();
        let encodings = initial_encodings(self.media_profile, kind, Vec::new())?.into_iter().map(|e| SenderEncoding::new(kind, e)).collect();
        let remote_track = match kind {
            TrackKind::Video => MediaStreamTrack::new_video(
                "remote video".into(),
                LiveVideoTrackSource::new_remote(640, 480, 30),
            ),
            TrackKind::Audio => MediaStreamTrack::new_audio(
                "remote audio".into(),
                LiveAudioTrackSource::new_remote(48_000, 2),
            ),
        };
        remote_track.expect_media(false);
        let msid_track = track.as_ref().map(|t| t.id_string())
            .filter(|id| !self.transceivers.iter().any(|t| t.sender.msid_track == *id)).unwrap_or_else(uuid_v4);
        self.transceivers.push(RtpTransceiver {
            id,
            mid,
            kind,
            direction,
            current_direction: None,
            sender: RtpSender { id: sender_id, kind, track, stream_ids, msid_track, encodings, last_parameters: None, parameters_spent: false, tones: Default::default() },
            receiver: RtpReceiver { id: receiver_id, kind, track: Arc::new(remote_track), stream_ids: Vec::new(), remote_ssrc: None, remote_rtx_ssrc: None, jitter_buffer_target: None },
            codec_preferences: Vec::new(),
            stopped: direction == TransceiverDirection::Stopped,
            remote_track_announced: false,
            by_add_track: false,
            by_pending_offer: false,
            has_sent: false,
        });
        Ok(self.transceivers.len() - 1)
    }

    /// W3C `pc.addTrack(track, streams...)`: takes the first sender of its kind that has no track
    /// and never sent, such as the one a remote offer made, else adds a transceiver.
    pub fn add_track(
        &mut self,
        track: Arc<MediaStreamTrack>,
        mut stream_ids: Vec<String>,
    ) -> Result<u64, RtcError> {
        self.ensure_open()?;
        let kind = track.kind();
        keep_first(&mut stream_ids);
        if self.transceivers.iter().any(|t| !t.stopped && t.sender.track.as_ref().is_some_and(|s| s.id() == track.id())) {
            return Err(RtcError::InvalidAccessError("a sender for this track already exists".into()));
        }
        self.track_registry.insert(&track);
        let free = self.transceivers.iter().position(|t| {
            t.kind == kind && !t.stopped && !t.has_sent && t.sender.track.is_none()
        });
        let idx = if let Some(i) = free {
            let tr = &mut self.transceivers[i];
            tr.sender.track = Some(track);
            tr.sender.stream_ids = stream_ids;
            tr.direction = match tr.direction {
                TransceiverDirection::RecvOnly => TransceiverDirection::SendRecv,
                TransceiverDirection::Inactive => TransceiverDirection::SendOnly,
                other => other,
            };
            tr.by_add_track |= tr.by_pending_offer;
            i
        } else {
            let i = self.make_transceiver(kind, TransceiverDirection::SendRecv, None, Some(track), stream_ids)?;
            self.transceivers[i].by_add_track = true;
            i
        };
        self.update_negotiation_needed();
        Ok(self.transceivers[idx].sender.id)
    }

    /// W3C `pc.removeTrack(sender_id)`.
    pub fn remove_track(&mut self, sender_id: u64) -> Result<(), RtcError> {
        self.ensure_open()?;
        if let Some(tr) = self.transceivers.iter_mut().find(|t| t.sender.id == sender_id) {
            if tr.stopped || tr.sender.track.take().is_none() { return Ok(()); }
            tr.direction = match tr.direction {
                TransceiverDirection::SendRecv => TransceiverDirection::RecvOnly,
                TransceiverDirection::SendOnly => TransceiverDirection::Inactive,
                other => other,
            };
            let cmd = self.sender_cmd(sender_id);
            self.command(cmd);
            self.update_negotiation_needed();
        }
        Ok(())
    }

    /// W3C `pc.addTransceiver(kind, direction)`.
    pub fn add_transceiver(
        &mut self,
        kind: TrackKind,
        direction: TransceiverDirection,
    ) -> Result<u64, RtcError> {
        self.ensure_open()?;
        let idx = self.make_transceiver(kind, direction, None, None, Vec::new())?;
        self.update_negotiation_needed();
        Ok(self.transceivers[idx].id)
    }

    /// W3C `sender.setStreams(streams...)`: the streams the peer finds the sent track in.
    pub fn set_streams(&mut self, sender_id: u64, mut stream_ids: Vec<String>) -> Result<(), RtcError> {
        self.ensure_open()?;
        let tr = self.transceivers.iter_mut().find(|t| t.sender.id == sender_id)
            .ok_or_else(|| RtcError::InvalidAccessError("unknown sender".into()))?;
        keep_first(&mut stream_ids);
        tr.sender.stream_ids = stream_ids;
        self.update_negotiation_needed();
        Ok(())
    }

    /// W3C `pc.createDataChannel(label, init)`.
    pub fn create_data_channel(
        &mut self,
        label: impl Into<String>,
        init: DataChannelInit,
    ) -> Result<DataChannelId, RtcError> {
        self.ensure_open()?;
        let label = label.into();
        let too_long = |s: &str| s.len() > usize::from(u16::MAX);
        if too_long(&label) || too_long(&init.protocol) {
            return Err(RtcError::TypeError("label or protocol longer than 65535 bytes".into()));
        }
        if init.max_retransmits.is_some() && init.max_packet_life_time.is_some() {
            return Err(RtcError::TypeError("maxRetransmits and maxPacketLifeTime exclude each other".into()));
        }
        let stream_id = if init.negotiated {
            let id = init.id.ok_or_else(|| RtcError::TypeError("a negotiated channel needs an id".into()))?;
            if id == u16::MAX {
                return Err(RtcError::TypeError("65535 is not a channel id".into()));
            }
            if (self.dtls_client.is_some() && id >= MAX_DATA_STREAMS) || self.stream_in_use(id) {
                return Err(RtcError::OperationError(format!("channel id {id} is in use or out of range")));
            }
            Some(id)
        } else {
            None
        };
        if self.data_channels.values().filter(|c| c.state != DataChannelState::Closed).count() >= self.policy.max_data_channels_per_pc {
            return Err(RtcError::QuotaExceededError(format!(
                "maximum data channels ({}) reached",
                self.policy.max_data_channels_per_pc
            )));
        }
        let id = DataChannelId(self.alloc_id());
        let meta = DataChannelMeta::new(id, label, init, stream_id);
        self.data_channels.insert(id, meta.clone());
        self.command(TransportCmd::CreateDataChannel(meta));
        self.assign_stream_ids()?;
        if !self.wants_data_section {
            self.wants_data_section = true;
            self.update_negotiation_needed();
        }
        Ok(id)
    }

    fn stream_in_use(&self, id: u16) -> bool {
        self.data_channels.values().any(|c| c.stream_id == Some(id) && c.state != DataChannelState::Closed)
    }

    /// Gives channels their stream once the DTLS role is known: even for the client, odd for the
    /// server (RFC 8832 section 6), lowest free id first, in creation order.
    fn assign_stream_ids(&mut self) -> Result<(), RtcError> {
        let Some(client) = self.dtls_client else { return Ok(()) };
        let waiting: Vec<DataChannelId> = self.data_channels.values()
            .filter(|c| c.stream_id.is_none_or(|s| s >= MAX_DATA_STREAMS) && c.state == DataChannelState::Connecting).map(|c| c.id).collect();
        let mut result = Ok(());
        for id in waiting {
            let free = (u16::from(!client)..MAX_DATA_STREAMS).step_by(2).find(|s| !self.stream_in_use(*s));
            let Some(meta) = self.data_channels.get_mut(&id) else { continue };
            // A negotiated id was chosen before the number of streams was known.
            let stream = free.filter(|_| meta.stream_id.is_none());
            let Some(stream_id) = stream else {
                meta.state = DataChannelState::Closed;
                self.events.push_back(RtcEvent::DataChannelState { id, state: DataChannelState::Closed });
                self.command(TransportCmd::CloseDataChannel { id });
                result = Err(RtcError::OperationError("no data channel stream is free".into()));
                continue;
            };
            meta.stream_id = Some(stream_id);
            self.events.push_back(RtcEvent::DataChannelOpened {
                id, label: meta.label.clone(), protocol: meta.protocol.clone(), stream_id,
            });
            self.command(TransportCmd::AssignStream { id, stream_id });
        }
        result
    }

    /// A channel's label, options, stream id and state, for channels of either side.
    pub fn data_channel(&self, id: DataChannelId) -> Option<&DataChannelMeta> {
        self.data_channels.get(&id)
    }

    pub fn data_channel_state(&self, id: DataChannelId) -> Option<DataChannelState> {
        self.data_channels.get(&id).map(|m| m.state)
    }

    pub fn data_channel_buffered_amount(&self, id: DataChannelId) -> usize {
        self.data_channels.get(&id).map_or(0, DataChannelMeta::buffered_amount)
    }

    pub fn set_data_channel_buffered_amount_low_threshold(&mut self, id: DataChannelId, bytes: usize) {
        if let Some(m) = self.data_channels.get_mut(&id) { m.buffered_amount_low_threshold = bytes; }
    }

    /// W3C `sctp.maxMessageSize`: the smaller of what the peer takes and what this side can send.
    pub fn max_message_size(&self) -> usize {
        let Descriptions { current_remote, pending_remote, .. } = &self.descriptions;
        // An offer says what its sender takes, which holds once it is answered.
        let settled = pending_remote.as_ref().filter(|d| d.desc.sdp_type != SdpType::Offer).or(current_remote.as_ref());
        match settled.and_then(|d| d.sdp.data()).map(|m| m.max_message_size) {
            // RFC 8841 section 6: 64 KiB when the peer names no limit, and 0 is no limit.
            None | Some(None) => 65_536.min(MAX_DC_MESSAGE_BYTES),
            Some(Some(0)) => MAX_DC_MESSAGE_BYTES,
            Some(Some(n)) => (n as usize).min(MAX_DC_MESSAGE_BYTES),
        }
    }

    pub fn send_data_channel(
        &mut self,
        id: DataChannelId,
        payload: DataChannelPayload,
    ) -> Result<(), RtcError> {
        self.ensure_open()?;
        let limit = self.max_message_size();
        // One send budget per association, so opening extra channels does not
        // multiply the memory that a slow peer can hold.
        // Charge every message for its queue slot even when bufferedAmount
        // is zero. Refuse synchronously so an accepted send is never evicted.
        let slot = std::mem::size_of::<TransportCmd>();
        let queued = self.data_channels.values().filter(|c| c.state != DataChannelState::Closed)
            .fold(0usize, |n, c| n.saturating_add(c.buffered_amount()).saturating_add(slot.saturating_mul(c.pending_messages)));
        let budget = (MAX_DC_MESSAGE_BYTES + slot).saturating_mul(self.policy.max_data_channels_per_pc);
        let meta = self
            .data_channels
            .get_mut(&id)
            .ok_or_else(|| RtcError::InvalidStateError("unknown data channel".into()))?;
        if meta.state != DataChannelState::Open {
            return Err(RtcError::InvalidStateError("data channel is not open".into()));
        }
        let len = payload.byte_len();
        if len > limit {
            return Err(RtcError::TypeError(format!("message of {len} bytes is larger than maxMessageSize ({limit})")));
        }
        if queued.saturating_add(len + slot) > budget || meta.buffered_amount().saturating_add(len) > MAX_DC_BUFFERED_BYTES {
            return Err(RtcError::OperationError("SCTP send queue full, retry after bufferedamountlow".into()));
        }
        meta.pending_messages += 1;
        meta.queued_bytes += len as u64;
        self.command(TransportCmd::SendDataChannel { id, payload });
        Ok(())
    }

    /// W3C `channel.close()`: what was sent still goes out, then the stream is reset.
    pub fn close_data_channel(&mut self, id: DataChannelId) {
        let Some(m) = self.data_channels.get_mut(&id) else { return };
        if matches!(m.state, DataChannelState::Closing | DataChannelState::Closed) { return; }
        m.state = DataChannelState::Closing;
        self.command(TransportCmd::CloseDataChannel { id });
    }

    /// Non-blocking drain of queued `RtcEvent`s (called on JS/UI tick). The ICE and connection
    /// states move at most once per batch, so a handler that reads one finds what its event told.
    pub fn poll_events(&mut self) -> Vec<RtcEvent> {
        for track in self.ending.drain(..) { track.stop(); }
        // A new task: what `setParameters` took is spent, and `getParameters` makes another.
        for t in &mut self.transceivers {
            if std::mem::replace(&mut t.sender.parameters_spent, true) { t.sender.last_parameters = None; }
        }
        if let Some(t) = &mut self.transport { self.incoming.extend(t.drain_events()); }
        while let Some(ev) = self.incoming.pop_front() {
            let moved = |of: fn(&RtcEvent) -> bool| self.events.iter().any(of);
            let wait = match &ev {
                TransportEvent::IceGathering(..) => moved(|e| matches!(e, RtcEvent::IceGatheringStateChange(_))),
                TransportEvent::IceConnection(_) | TransportEvent::DtlsState(_) =>
                    moved(|e| matches!(e, RtcEvent::IceConnectionStateChange(_) | RtcEvent::ConnectionStateChange(_))),
                _ => false,
            };
            if wait {
                self.incoming.push_front(ev);
                break;
            }
            match ev {
                TransportEvent::IceGathering(round, st) => {
                    if round != self.gathering_round || self.ice_gathering_state == st { continue; }
                    self.ice_gathering_state = st;
                    if st == IceGatheringState::Complete {
                        self.finish_local_candidates();
                        let last = IceCandidateInit { username_fragment: Some(self.gathering_ufrag()), ..self.transport_section() };
                        self.events.push_back(RtcEvent::IceCandidate(Some(last)));
                    }
                    self.events.push_back(RtcEvent::IceGatheringStateChange(st));
                    if st == IceGatheringState::Complete { self.events.push_back(RtcEvent::IceCandidate(None)); }
                }
                TransportEvent::IceConnection(st) => {
                    if self.ice_connection_state != st {
                        self.ice_connection_state = st;
                        self.events.push_back(RtcEvent::IceConnectionStateChange(st));
                        self.recompute_connection_state();
                    }
                }
                TransportEvent::DtlsState(st) => {
                    if self.dtls_state != st {
                        self.dtls_state = st;
                        self.events.push_back(RtcEvent::DtlsStateChange(st));
                        self.recompute_connection_state();
                    }
                }
                TransportEvent::DtlsFailed(why) => self.events.push_back(RtcEvent::DtlsError(why)),
                TransportEvent::SctpState(state, streams) => {
                    if self.sctp.state != state { self.events.push_back(RtcEvent::SctpStateChange(state)); }
                    self.sctp = Sctp { state, streams: streams.or(self.sctp.streams.filter(|_| state == SctpTransportState::Closed)) };
                }
                TransportEvent::SelectedPair => self.events.push_back(RtcEvent::SelectedCandidatePairChange),
                TransportEvent::LocalCandidate(round, c) => if round == self.gathering_round { self.on_local_candidate(c); },
                TransportEvent::ServerFailed(round, f) => if round == self.gathering_round {
                    self.events.push_back(RtcEvent::IceCandidateError {
                        address: f.local.map(|a| a.ip().to_string()), port: f.local.map_or(0, |a| a.port()),
                        url: f.url, error_code: f.code, error_text: f.why,
                    });
                },
                TransportEvent::Submitted(id, count) => {
                    if let Some(m) = self.data_channels.get_mut(&id) { m.pending_messages = m.pending_messages.saturating_sub(count); }
                }
                TransportEvent::Transmitted(id, total) => {
                    if self.data_channels.get_mut(&id).is_some_and(|m| m.note_transmitted(total)) {
                        self.events.push_back(RtcEvent::DataChannelBufferedAmountLow { id });
                    }
                }
                TransportEvent::RemoteChannel(meta) => {
                    self.events.push_back(RtcEvent::DataChannelOpened {
                        id: meta.id, label: meta.label.clone(), protocol: meta.protocol.clone(),
                        stream_id: meta.stream_id.unwrap_or_default(),
                    });
                    self.events.push_back(RtcEvent::DataChannelState { id: meta.id, state: meta.state });
                    self.data_channels.insert(meta.id, DataChannelMeta { was_open: meta.state == DataChannelState::Open, ..meta });
                }
                TransportEvent::Rtc(rtc_ev) => {
                    if let RtcEvent::DataChannelState { id, state } = &rtc_ev {
                        if let Some(m) = self.data_channels.get_mut(id) {
                            // Script closed it before it heard that it had opened.
                            if *state == DataChannelState::Open && m.state != DataChannelState::Connecting { continue; }
                            m.state = *state;
                            m.was_open |= *state == DataChannelState::Open;
                        }
                    }
                    self.events.push_back(rtc_ev);
                }
            }
        }
        self.events.drain(..).collect()
    }

    /// W3C `pc.close()`. Returns at once: the transport thread says goodbye to the peer and ends
    /// on its own. Script hears nothing of it, so nothing is queued.
    pub fn close(&mut self) {
        if self.signaling_state == SignalingState::Closed {
            return;
        }
        self.transport = None;
        for tr in self.transceivers.iter_mut().chain(&mut self.removed) {
            tr.end();
            tr.receiver.track.stop();
        }
        self.ending.clear();
        for m in self.data_channels.values_mut() {
            m.state = DataChannelState::Closed;
        }
        self.events.clear();
        self.incoming.clear();
        self.operations.clear();
        self.signaling_state = SignalingState::Closed;
        self.ice_connection_state = IceConnectionState::Closed;
        self.dtls_state = DtlsTransportState::Closed;
        self.connection_state = PeerConnectionState::Closed;
    }

    fn set_signaling_state(&mut self, next: SignalingState) {
        if self.signaling_state != next {
            self.signaling_state = next;
            self.events.push_back(RtcEvent::SignalingStateChange(next));
        }
    }

    fn recompute_connection_state(&mut self) {
        let next = PeerConnectionState::derive(
            self.signaling_state,
            self.ice_connection_state,
            self.dtls_state,
        );
        if self.connection_state != next {
            self.connection_state = next;
            self.events.push_back(RtcEvent::ConnectionStateChange(next));
        }
    }
}

impl Drop for RtcPeerConnection {
    fn drop(&mut self) {
        self.close();
    }
}

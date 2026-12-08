//! `RtcPeerConnection` coordinator implementing RFC 8829 Unified Plan JSEP offer/answer/rollback,
//! trickle ICE, transceiver/sender/receiver management, `RTCDataChannel`, `getStats()`,
//! resource caps, and strictly opt-in / SSRF-hardened defaults.

#[path = "transceiver.rs"]
pub(crate) mod transceiver;

use crate::{
    datachannel::{
        DataChannelCounters, DataChannelMeta, MAX_DC_BUFFERED_BYTES, MAX_DC_MESSAGE_BYTES,
    },
    peer_state::{
        DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState, DtlsTransportState,
        IceCandidateInit, IceConnectionState, IceGatheringState, IceTransportPolicy,
        PeerConnectionState, RollbackSnapshot, RtcConfiguration, RtcEvent, RtcStatsReport,
        RtpReceiver, RtpSender, RtpTransceiver, SdpType, SessionDescription, SignalingState,
        TransceiverDirection,
    },
    privacy::{
        derive_ice_security_policy, parse_and_validate_ice_server_url, ParsedIceServer,
    },
    stream::{LiveAudioTrackSource, LiveVideoTrackSource, MediaStreamTrack, TrackKind},
    transport::{TransportCmd, TransportEvent, TransportHandle, TransportInit},
    RtcError,
};
use makepad_network::tls::os_random;
use makepad_web_types::rtc::{IcePrivacyPolicy, RtcPolicyConfig, WebRtcPolicy};
use makepad_webrtc::{
    dtls12::ServerIdentity,
    ice_full::{is_target_allowed, IceCandidate, IceRole, IceSecurityPolicy},
    rtp_mux::TransceiverConfig,
    sdp_jsep::{
        self, AnswerParams, JsepSession, LocalTransceiverSpec, MediaKind, OfferParams, SetupRole,
        EXT_MID,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{atomic::Ordering, Arc},
};

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let _ = os_random(&mut buf);
    let mut s = String::with_capacity(bytes * 2);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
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
    policy: RtcPolicyConfig,
    ice_security: IceSecurityPolicy,
    parsed_servers: Vec<(ParsedIceServer, Option<String>, Option<String>)>,
    session_id: u64,
    session_version: u64,
    local_ufrag: String,
    local_pwd: String,
    local_fingerprint: [u8; 32],
    cname: String,
    signaling_state: SignalingState,
    ice_gathering_state: IceGatheringState,
    ice_connection_state: IceConnectionState,
    dtls_state: DtlsTransportState,
    connection_state: PeerConnectionState,
    current_local: Option<(SessionDescription, JsepSession)>,
    pending_local: Option<(SessionDescription, JsepSession)>,
    current_remote: Option<(SessionDescription, JsepSession)>,
    pending_remote: Option<(SessionDescription, JsepSession)>,
    rollback: Option<RollbackSnapshot>,
    transceivers: Vec<RtpTransceiver>,
    pub(crate) track_registry: transceiver::TrackRegistry,
    sender_bindings: HashMap<u64, transceiver::SenderBinding>,
    retry_transport_sync: Option<bool>,
    data_channels: HashMap<DataChannelId, DataChannelMeta>,
    has_datachannel_mline: bool,
    datachannel_mid: Option<String>,
    local_candidates: Vec<IceCandidate>,
    remote_candidates_count: usize,
    next_id: u64,
    next_mid_num: u64,
    events: VecDeque<RtcEvent>,
    transport: Option<TransportHandle>,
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
        if config.ice_servers.len() > policy.max_ice_servers {
            return Err(RtcError::QuotaExceededError(format!(
                "iceServers count {} exceeds cap {}",
                config.ice_servers.len(),
                policy.max_ice_servers
            )));
        }

        let ice_security = derive_ice_security_policy(&policy, origin, has_media_grant);
        let relay_only = config.ice_transport_policy == IceTransportPolicy::Relay
            || policy.ice_privacy == IcePrivacyPolicy::RelayOnly;

        let mut parsed_servers = Vec::new();
        for srv in &config.ice_servers {
            for url in &srv.urls {
                if parsed_servers.len() >= policy.max_ice_servers {
                    break;
                }
                let parsed = parse_and_validate_ice_server_url(url, &ice_security)
                    .map_err(|e| RtcError::SecurityError(e.into()))?;
                parsed_servers.push((parsed, srv.username.clone(), srv.credential.clone()));
            }
        }

        let identity = ServerIdentity::generate()
            .map_err(|e| RtcError::OperationError(format!("DTLS identity gen failed: {e}")))?;
        let local_fingerprint = identity.fingerprint();
        let local_ufrag = random_hex(4);
        let local_pwd = random_hex(12);
        let tie_breaker = random_u64();

        let transport = TransportHandle::spawn(TransportInit {
            local_ufrag: local_ufrag.clone(),
            local_pwd: local_pwd.clone(),
            tie_breaker,
            identity,
            ice_security,
            ice_privacy: policy.ice_privacy,
            has_media_grant,
            relay_only,
        })
        .map_err(RtcError::OperationError)?;

        Ok(Self {
            policy, ice_security, parsed_servers,
            session_id: random_u64() & 0x7fff_ffff_ffff_ffff, session_version: 2,
            local_ufrag, local_pwd, local_fingerprint,
            cname: format!("makepad-{}", random_hex(4)),
            signaling_state: SignalingState::Stable, ice_gathering_state: IceGatheringState::New,
            ice_connection_state: IceConnectionState::New, dtls_state: DtlsTransportState::New,
            connection_state: PeerConnectionState::New,
            current_local: None, pending_local: None, current_remote: None, pending_remote: None,
            track_registry: Default::default(), sender_bindings: HashMap::new(), retry_transport_sync: None,
            rollback: None, transceivers: Vec::new(), data_channels: HashMap::new(),
            has_datachannel_mline: false, datachannel_mid: None,
            local_candidates: Vec::new(), remote_candidates_count: 0,
            next_id: 1, next_mid_num: 0, events: VecDeque::new(), transport: Some(transport),
        })
    }

    pub fn signaling_state(&self) -> SignalingState { self.signaling_state }
    pub fn ice_gathering_state(&self) -> IceGatheringState { self.ice_gathering_state }
    pub fn ice_connection_state(&self) -> IceConnectionState { self.ice_connection_state }
    pub fn connection_state(&self) -> PeerConnectionState { self.connection_state }
    pub fn local_description(&self) -> Option<&SessionDescription> {
        self.pending_local.as_ref().or(self.current_local.as_ref()).map(|(d, _)| d)
    }
    pub fn remote_description(&self) -> Option<&SessionDescription> {
        self.pending_remote.as_ref().or(self.current_remote.as_ref()).map(|(d, _)| d)
    }
    pub fn transceivers(&self) -> &[RtpTransceiver] { &self.transceivers }

    pub fn track_by_id(&self, track_id: crate::stream::TrackId) -> Option<Arc<MediaStreamTrack>> {
        for t in &self.transceivers {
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

    fn alloc_mid(&mut self) -> String {
        loop {
            let cand = self.next_mid_num.to_string();
            self.next_mid_num = self.next_mid_num.saturating_add(1);
            let used = self.transceivers.iter().any(|t| t.mid.as_deref() == Some(cand.as_str()))
                || self.datachannel_mid.as_deref() == Some(cand.as_str());
            if !used {
                return cand;
            }
        }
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
        if self.transceivers.len() >= self.policy.max_transceivers_per_pc {
            return Err(RtcError::QuotaExceededError(format!(
                "transceiver cap ({}) exceeded",
                self.policy.max_transceivers_per_pc
            )));
        }
        let id = self.alloc_id();
        let sender_id = self.alloc_id();
        let receiver_id = self.alloc_id();
        let ssrc = random_u32();
        let rtx_ssrc = (kind == TrackKind::Video).then(random_u32);
        let remote_track = match kind {
            TrackKind::Video => Arc::new(MediaStreamTrack::new_video(
                "remote-video".into(),
                LiveVideoTrackSource::new_remote(640, 480, 30),
            )),
            TrackKind::Audio => Arc::new(MediaStreamTrack::new_audio(
                "remote-audio".into(),
                LiveAudioTrackSource::new_remote(48_000, 1),
            )),
        };
        let (pt, rtx_pt) = match kind {
            TrackKind::Audio => (111, None),
            TrackKind::Video => (102, Some(103)),
        };
        self.transceivers.push(RtpTransceiver {
            id,
            mid,
            kind,
            direction,
            current_direction: None,
            sender: RtpSender { id: sender_id, kind, track, stream_ids, ssrc, rtx_ssrc },
            receiver: RtpReceiver { id: receiver_id, kind, track: remote_track, remote_ssrc: None, remote_rtx_ssrc: None },
            payload_type: pt,
            rtx_payload_type: rtx_pt,
            mid_ext_id: Some(1),
            stopped: direction == TransceiverDirection::Stopped,
            remote_track_announced: false,
        });
        Ok(self.transceivers.len() - 1)
    }

    /// W3C `pc.addTrack(track, streams...)`.
    pub fn add_track(
        &mut self,
        track: Arc<MediaStreamTrack>,
        stream_ids: Vec<String>,
    ) -> Result<u64, RtcError> {
        self.ensure_open()?;
        let kind = track.kind();
        self.track_registry.insert(&track);
        let idx = self.make_transceiver(
            kind,
            TransceiverDirection::SendRecv,
            None,
            Some(track),
            stream_ids,
        )?;
        let sender_id = self.transceivers[idx].sender.id;
        self.events.push_back(RtcEvent::NegotiationNeeded);
        Ok(sender_id)
    }

    /// W3C `pc.removeTrack(sender_id)`.
    pub fn remove_track(&mut self, sender_id: u64) -> Result<(), RtcError> {
        self.ensure_open()?;
        if let Some(tr) = self.transceivers.iter_mut().find(|t| t.sender.id == sender_id) {
            if tr.sender.track.take().is_none() { return Ok(()); }
            if let Some(binding) = self.sender_bindings.get(&sender_id) { binding.set(None); }
            tr.direction = match tr.direction {
                TransceiverDirection::SendRecv => TransceiverDirection::RecvOnly,
                TransceiverDirection::SendOnly => TransceiverDirection::Inactive,
                other => other,
            };
            self.events.push_back(RtcEvent::NegotiationNeeded);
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
        let id = self.transceivers[idx].id;
        self.events.push_back(RtcEvent::NegotiationNeeded);
        Ok(id)
    }

    /// W3C `pc.createDataChannel(label, init)`.
    pub fn create_data_channel(
        &mut self,
        label: impl Into<String>,
        init: DataChannelInit,
    ) -> Result<DataChannelId, RtcError> {
        self.ensure_open()?;
        if self.data_channels.len() >= self.policy.max_data_channels_per_pc {
            return Err(RtcError::QuotaExceededError(format!(
                "maximum data channels ({}) reached",
                self.policy.max_data_channels_per_pc
            )));
        }
        if init.max_retransmits.is_some() && init.max_packet_life_time.is_some() {
            return Err(RtcError::InvalidAccessError(
                "cannot specify both maxRetransmits and maxPacketLifeTime".into(),
            ));
        }
        let id = DataChannelId(self.alloc_id());
        let label_str = label.into();
        let counters = DataChannelCounters::new();
        let meta = DataChannelMeta {
            id, label: label_str.clone(), protocol: init.protocol.clone(),
            ordered: init.ordered, max_packet_life_time: init.max_packet_life_time,
            max_retransmits: init.max_retransmits, negotiated: init.negotiated,
            stream_id: if init.negotiated { init.id } else { None },
            state: DataChannelState::Connecting, counters: Arc::clone(&counters),
            messages_sent: 0, bytes_sent: 0, messages_received: 0, bytes_received: 0,
        };
        self.data_channels.insert(id, meta);
        if let Some(t) = &self.transport {
            t.send(TransportCmd::CreateDataChannel { id, label: label_str, init, counters });
        }
        if !self.has_datachannel_mline {
            self.has_datachannel_mline = true;
            self.events.push_back(RtcEvent::NegotiationNeeded);
        }
        Ok(id)
    }

    pub fn data_channel_state(&self, id: DataChannelId) -> Option<DataChannelState> {
        self.data_channels.get(&id).map(|m| m.state)
    }

    pub fn data_channel_buffered_amount(&self, id: DataChannelId) -> usize {
        self.data_channels
            .get(&id)
            .map_or(0, |m| m.counters.buffered_amount())
    }

    pub fn set_data_channel_buffered_amount_low_threshold(&self, id: DataChannelId, bytes: usize) {
        if let Some(m) = self.data_channels.get(&id) {
            m.counters.low_threshold.store(bytes, Ordering::Release);
        }
    }

    pub fn send_data_channel(
        &self,
        id: DataChannelId,
        payload: DataChannelPayload,
    ) -> Result<(), RtcError> {
        self.ensure_open()?;
        let meta = self
            .data_channels
            .get(&id)
            .ok_or_else(|| RtcError::InvalidStateError("unknown data channel".into()))?;
        if meta.state != DataChannelState::Open {
            return Err(RtcError::InvalidStateError("data channel is not open".into()));
        }
        let len = payload.byte_len();
        if len > MAX_DC_MESSAGE_BYTES {
            return Err(RtcError::OperationError("data channel message exceeds 256 KiB cap".into()));
        }
        let buffered = meta.counters.buffered_amount();
        if buffered.saturating_add(len) > MAX_DC_BUFFERED_BYTES {
            return Err(RtcError::QuotaExceededError("data channel send buffer full (16 MiB)".into()));
        }
        // Increment synchronously so JS reads updated bufferedAmount right after send().
        meta.counters.sent_total.fetch_add(len as u64, Ordering::AcqRel);
        if let Some(t) = &self.transport {
            t.send(TransportCmd::SendDataChannel { id, payload });
        }
        Ok(())
    }

    pub fn close_data_channel(&mut self, id: DataChannelId) {
        if let Some(m) = self.data_channels.get_mut(&id) {
            m.state = DataChannelState::Closing;
        }
        if let Some(t) = &self.transport {
            t.send(TransportCmd::CloseDataChannel { id });
        }
    }

    /// W3C `pc.createOffer()`.
    pub fn create_offer(&mut self) -> Result<SessionDescription, RtcError> {
        self.ensure_open()?;
        for i in 0..self.transceivers.len() {
            if self.transceivers[i].mid.is_none() {
                let mid = self.alloc_mid();
                self.transceivers[i].mid = Some(mid);
            }
        }
        let include_dc = self.has_datachannel_mline || !self.data_channels.is_empty();
        if include_dc && self.datachannel_mid.is_none() {
            self.datachannel_mid = Some(self.alloc_mid());
        }
        let specs = self.local_transceiver_specs();
        let session = sdp_jsep::create_offer(&OfferParams {
            session_id: self.session_id,
            session_version: self.session_version,
            ice_ufrag: self.local_ufrag.clone(),
            ice_pwd: self.local_pwd.clone(),
            fingerprint_sha256: self.local_fingerprint,
            cname: self.cname.clone(),
            transceivers: specs,
            include_datachannel: include_dc,
            datachannel_mid: self.datachannel_mid.clone().unwrap_or_else(|| "0".into()),
            candidates: self.local_candidates.clone(),
            end_of_candidates: self.ice_gathering_state == IceGatheringState::Complete,
        });
        Ok(SessionDescription {
            sdp_type: SdpType::Offer,
            sdp: session.serialize(),
        })
    }

    /// W3C `pc.createAnswer()`.
    pub fn create_answer(&mut self) -> Result<SessionDescription, RtcError> {
        self.ensure_open()?;
        if !matches!(self.signaling_state, SignalingState::HaveRemoteOffer | SignalingState::HaveLocalPranswer) {
            return Err(RtcError::InvalidStateError(
                "createAnswer requires HaveRemoteOffer or HaveLocalPranswer state".into(),
            ));
        }
        let (_, remote_parsed) = self
            .pending_remote
            .as_ref()
            .or(self.current_remote.as_ref())
            .ok_or_else(|| RtcError::InvalidStateError("missing remote offer".into()))?
            .clone();
        let specs = self.local_transceiver_specs();
        let answer = sdp_jsep::create_answer(
            &remote_parsed,
            &AnswerParams {
                session_id: self.session_id,
                session_version: self.session_version,
                ice_ufrag: self.local_ufrag.clone(),
                ice_pwd: self.local_pwd.clone(),
                fingerprint_sha256: self.local_fingerprint,
                cname: self.cname.clone(),
                prefer_dtls_active: true,
                transceivers: specs,
                candidates: self.local_candidates.clone(),
                end_of_candidates: self.ice_gathering_state == IceGatheringState::Complete,
            },
        )
        .map_err(|e| RtcError::OperationError(format!("createAnswer failed: {e:?}")))?;
        Ok(SessionDescription {
            sdp_type: SdpType::Answer,
            sdp: answer.serialize(),
        })
    }

    fn local_transceiver_specs(&self) -> Vec<LocalTransceiverSpec> {
        self.transceivers
            .iter()
            .filter_map(|t| {
                let mid = t.mid.clone()?;
                let msid = t.sender.track.as_ref().map(|trk| {
                    let sid = t.sender.stream_ids.first().cloned().unwrap_or_else(|| "-".into());
                    (sid, trk.id_string())
                });
                Some(LocalTransceiverSpec {
                    mid,
                    kind: t.media_kind(),
                    direction: t.direction.to_sdp(),
                    ssrc: t.sender.ssrc,
                    rtx_ssrc: t.sender.rtx_ssrc,
                    msid,
                })
            })
            .collect()
    }

    /// W3C `pc.setLocalDescription(desc)` (RFC 8829 §5.6 including Rollback).
    pub fn set_local_description(&mut self, desc: SessionDescription) -> Result<(), RtcError> {
        self.ensure_open()?;
        if desc.sdp_type == SdpType::Rollback {
            if !matches!(self.signaling_state, SignalingState::HaveLocalOffer | SignalingState::HaveLocalPranswer) {
                return Err(RtcError::InvalidStateError("cannot rollback local description in current state".into()));
            }
            self.apply_rollback();
            return Ok(());
        }
        if desc.sdp.len() > self.policy.max_sdp_bytes {
            return Err(RtcError::OperationError("SDP exceeds max_sdp_bytes".into()));
        }
        let parsed = sdp_jsep::parse_sdp(&desc.sdp)
            .map_err(|e| RtcError::OperationError(format!("invalid local SDP: {e:?}")))?;

        match desc.sdp_type {
            SdpType::Offer => {
                if !matches!(self.signaling_state, SignalingState::Stable | SignalingState::HaveLocalOffer) {
                    return Err(RtcError::InvalidStateError("setLocalDescription(offer) invalid state".into()));
                }
                if self.signaling_state == SignalingState::Stable {
                    self.save_rollback();
                }
                self.pending_local = Some((desc, parsed));
                self.set_signaling_state(SignalingState::HaveLocalOffer);
                if let Some(t) = &self.transport {
                    t.send(TransportCmd::SetIceRole(IceRole::Controlling));
                    t.send(TransportCmd::StartGathering {
                        servers: self.parsed_servers.clone(),
                    });
                }
            }
            SdpType::Answer => {
                if !matches!(self.signaling_state, SignalingState::HaveRemoteOffer | SignalingState::HaveLocalPranswer) {
                    return Err(RtcError::InvalidStateError("setLocalDescription(answer) invalid state".into()));
                }
                let local_setup = parsed.effective_setup().unwrap_or(SetupRole::Active);
                let is_client = local_setup == SetupRole::Active;
                if let Some(remote) = self.pending_remote.take() {
                    self.current_remote = Some(remote);
                }
                self.current_local = Some((desc, parsed.clone()));
                self.pending_local = None;
                self.rollback = None;
                self.set_signaling_state(SignalingState::Stable);
                if let Some(fp) = self.current_remote.as_ref().and_then(|(_, r)| r.effective_fingerprint()) {
                    if let Some(t) = &self.transport {
                        t.send(TransportCmd::ConfigureDtls {
                            remote_fingerprint: fp,
                            is_client: Some(is_client),
                        });
                        t.send(TransportCmd::StartGathering {
                            servers: self.parsed_servers.clone(),
                        });
                    }
                }
                self.sync_transceivers_to_transport(true);
            }
            SdpType::Pranswer => {
                if !matches!(self.signaling_state, SignalingState::HaveRemoteOffer | SignalingState::HaveLocalPranswer) {
                    return Err(RtcError::InvalidStateError("setLocalDescription(pranswer) invalid state".into()));
                }
                self.pending_local = Some((desc, parsed));
                self.set_signaling_state(SignalingState::HaveLocalPranswer);
            }
            SdpType::Rollback => return Ok(()),
        }
        self.session_version = self.session_version.saturating_add(1);
        Ok(())
    }

    /// W3C `pc.setRemoteDescription(desc)` (RFC 8829 §5.6 including Rollback).
    pub fn set_remote_description(&mut self, desc: SessionDescription) -> Result<(), RtcError> {
        self.ensure_open()?;
        if desc.sdp_type == SdpType::Rollback {
            if !matches!(self.signaling_state, SignalingState::HaveRemoteOffer | SignalingState::HaveRemotePranswer) {
                return Err(RtcError::InvalidStateError("cannot rollback remote description in current state".into()));
            }
            self.apply_rollback();
            return Ok(());
        }
        if desc.sdp.len() > self.policy.max_sdp_bytes {
            return Err(RtcError::OperationError("remote SDP exceeds max_sdp_bytes".into()));
        }
        let parsed = sdp_jsep::parse_sdp(&desc.sdp)
            .map_err(|e| RtcError::OperationError(format!("invalid remote SDP: {e:?}")))?;
        let remote_fp = parsed
            .effective_fingerprint()
            .ok_or_else(|| RtcError::OperationError("remote SDP missing required sha-256 fingerprint".into()))?;
        let remote_ufrag = parsed
            .effective_ufrag()
            .ok_or_else(|| RtcError::OperationError("remote SDP missing ice-ufrag".into()))?
            .to_string();
        let remote_pwd = parsed
            .effective_pwd()
            .ok_or_else(|| RtcError::OperationError("remote SDP missing ice-pwd".into()))?
            .to_string();

        match desc.sdp_type {
            SdpType::Offer => {
                if !matches!(self.signaling_state, SignalingState::Stable | SignalingState::HaveRemoteOffer) {
                    return Err(RtcError::InvalidStateError("setRemoteDescription(offer) invalid state".into()));
                }
                if self.signaling_state == SignalingState::Stable {
                    self.save_rollback();
                }
                self.apply_remote_media(&parsed)?;
                self.pending_remote = Some((desc, parsed.clone()));
                self.set_signaling_state(SignalingState::HaveRemoteOffer);
                if let Some(t) = &self.transport {
                    t.send(TransportCmd::SetIceRole(IceRole::Controlled));
                    t.send(TransportCmd::SetRemoteIce { ufrag: remote_ufrag, pwd: remote_pwd });
                    t.send(TransportCmd::ConfigureDtls { remote_fingerprint: remote_fp, is_client: None });
                }
            }
            SdpType::Answer => {
                if !matches!(self.signaling_state, SignalingState::HaveLocalOffer | SignalingState::HaveRemotePranswer) {
                    return Err(RtcError::InvalidStateError("setRemoteDescription(answer) invalid state".into()));
                }
                self.apply_remote_media(&parsed)?;
                let remote_setup = parsed.effective_setup().unwrap_or(SetupRole::Active);
                let we_are_client = remote_setup == SetupRole::Passive;
                if let Some(local) = self.pending_local.take() {
                    self.current_local = Some(local);
                }
                self.current_remote = Some((desc, parsed.clone()));
                self.pending_remote = None;
                self.rollback = None;
                self.set_signaling_state(SignalingState::Stable);
                if let Some(t) = &self.transport {
                    t.send(TransportCmd::SetRemoteIce { ufrag: remote_ufrag, pwd: remote_pwd });
                    t.send(TransportCmd::ConfigureDtls {
                        remote_fingerprint: remote_fp,
                        is_client: Some(we_are_client),
                    });
                }
                self.sync_transceivers_to_transport(false);
            }
            SdpType::Pranswer => {
                if !matches!(self.signaling_state, SignalingState::HaveLocalOffer | SignalingState::HaveRemotePranswer) {
                    return Err(RtcError::InvalidStateError("setRemoteDescription(pranswer) invalid state".into()));
                }
                self.apply_remote_media(&parsed)?;
                self.pending_remote = Some((desc, parsed.clone()));
                self.set_signaling_state(SignalingState::HaveRemotePranswer);
            }
            SdpType::Rollback => return Ok(()),
        }

        // Forward any embedded candidates in remote SDP (capped + SSRF-checked).
        for m in &parsed.media {
            for cand in &m.candidates {
                if self.remote_candidates_count >= self.policy.max_ice_candidates_per_pc {
                    break;
                }
                if is_target_allowed(cand.addr, &self.ice_security) || cand.mdns_host.is_some() {
                    self.remote_candidates_count += 1;
                    if let Some(t) = &self.transport {
                        t.send(TransportCmd::AddRemoteCandidate(cand.clone()));
                    }
                }
            }
            if m.end_of_candidates {
                if let Some(t) = &self.transport {
                    t.send(TransportCmd::RemoteEndOfCandidates);
                }
            }
        }
        Ok(())
    }

    fn apply_remote_media(&mut self, remote: &JsepSession) -> Result<(), RtcError> {
        for m in &remote.media {
            if m.kind == MediaKind::Application {
                self.has_datachannel_mline = true;
                self.datachannel_mid = Some(m.mid.clone());
                continue;
            }
            let kind = match m.kind {
                MediaKind::Audio => TrackKind::Audio,
                MediaKind::Video => TrackKind::Video,
                MediaKind::Application => continue,
            };
            let idx = if let Some(i) = self.transceivers.iter().position(|t| t.mid.as_deref() == Some(m.mid.as_str())) {
                i
            } else if let Some(i) = self.transceivers.iter().position(|t| t.mid.is_none() && t.kind == kind) {
                self.transceivers[i].mid = Some(m.mid.clone());
                i
            } else {
                self.make_transceiver(kind, TransceiverDirection::RecvOnly, Some(m.mid.clone()), None, Vec::new())?
            };

            let (r_ssrc, r_rtx_ssrc) = m.primary_and_rtx_ssrc();
            let tr = &mut self.transceivers[idx];
            if let Some(c) = m.codecs.first() {
                tr.payload_type = c.pt;
                tr.rtx_payload_type = c.rtx_pt;
            }
            if let Some(ext_id) = m.extmap_id(EXT_MID) {
                tr.mid_ext_id = Some(ext_id);
            }
            if r_ssrc.is_some() {
                tr.receiver.remote_ssrc = r_ssrc;
            }
            if r_rtx_ssrc.is_some() {
                tr.receiver.remote_rtx_ssrc = r_rtx_ssrc;
            }
            if m.direction.sends() && !tr.remote_track_announced {
                tr.remote_track_announced = true;
                let stream_ids = m.msid.as_ref().map(|(s, _)| vec![s.clone()]).unwrap_or_default();
                self.events.push_back(RtcEvent::Track {
                    transceiver_id: tr.id,
                    mid: m.mid.clone(),
                    track_id: tr.receiver.track.id(),
                    stream_ids,
                });
            }
        }
        Ok(())
    }

    /// W3C `pc.addIceCandidate(cand)`.
    pub fn add_ice_candidate(&mut self, cand: IceCandidateInit) -> Result<(), RtcError> {
        self.ensure_open()?;
        if self.remote_description().is_none() {
            return Err(RtcError::InvalidStateError(
                "cannot addIceCandidate before setRemoteDescription".into(),
            ));
        }
        if cand.candidate.trim().is_empty() {
            if let Some(t) = &self.transport {
                t.send(TransportCmd::RemoteEndOfCandidates);
            }
            return Ok(());
        }
        if self.remote_candidates_count >= self.policy.max_ice_candidates_per_pc {
            return Ok(()); // Bounded drop per spec/cap.
        }
        let Some(parsed) = IceCandidate::parse_sdp(&cand.candidate) else {
            return Ok(()); // Ignore unsupported/TCP candidates gracefully.
        };
        if parsed.mdns_host.is_none() && !is_target_allowed(parsed.addr, &self.ice_security) {
            return Ok(()); // Hard SSRF / blocked-port drop.
        }
        self.remote_candidates_count += 1;
        if let Some(t) = &self.transport {
            t.send(TransportCmd::AddRemoteCandidate(parsed));
        }
        Ok(())
    }

    pub fn get_stats(&self) -> RtcStatsReport {
        self.transport
            .as_ref()
            .map_or_else(RtcStatsReport::default, TransportHandle::stats_snapshot)
    }

    /// Non-blocking drain of all queued `RtcEvent`s (called on JS/UI tick).
    pub fn poll_events(&mut self) -> Vec<RtcEvent> {
        if let Some(local_answer) = self.retry_transport_sync {
            self.sync_transceivers_to_transport(local_answer);
        }
        let actor_events = self
            .transport
            .as_ref()
            .map(TransportHandle::drain_events)
            .unwrap_or_default();
        for ev in actor_events {
            match ev {
                TransportEvent::IceGathering(st) => {
                    if self.ice_gathering_state != st {
                        self.ice_gathering_state = st;
                        self.events.push_back(RtcEvent::IceGatheringStateChange(st));
                    }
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
                        self.recompute_connection_state();
                    }
                }
                TransportEvent::LocalCandidate(maybe) => {
                    let init = maybe.map(|c| {
                        self.local_candidates.push(c.clone());
                        let mid = self
                            .transceivers
                            .first()
                            .and_then(|t| t.mid.clone())
                            .or_else(|| self.datachannel_mid.clone())
                            .unwrap_or_else(|| "0".into());
                        IceCandidateInit {
                            candidate: c.to_sdp_value(),
                            sdp_mid: Some(mid),
                            sdp_mline_index: Some(0),
                            username_fragment: Some(self.local_ufrag.clone()),
                        }
                    });
                    self.events.push_back(RtcEvent::IceCandidate(init));
                }
                TransportEvent::Rtc(rtc_ev) => {
                    match &rtc_ev {
                        RtcEvent::DataChannelOpened { id, label, protocol, stream_id } => {
                            self.data_channels.entry(*id).or_insert_with(|| DataChannelMeta {
                                id: *id, label: label.clone(), protocol: protocol.clone(),
                                ordered: true, max_packet_life_time: None, max_retransmits: None,
                                negotiated: false, stream_id: Some(*stream_id),
                                state: DataChannelState::Open, counters: DataChannelCounters::new(),
                                messages_sent: 0, bytes_sent: 0, messages_received: 0, bytes_received: 0,
                            });
                        }
                        RtcEvent::DataChannelState { id, state } => {
                            if let Some(m) = self.data_channels.get_mut(id) {
                                m.state = *state;
                            }
                        }
                        _ => {}
                    }
                    self.events.push_back(rtc_ev);
                }
            }
        }
        self.events.drain(..).collect()
    }

    pub fn close(&mut self) {
        if self.signaling_state == SignalingState::Closed {
            return;
        }
        if let Some(mut t) = self.transport.take() {
            t.shutdown();
        }
        self.sender_bindings.clear();
        for tr in &self.transceivers {
            tr.receiver.track.stop();
        }
        for m in self.data_channels.values_mut() {
            m.state = DataChannelState::Closed;
        }
        self.ice_connection_state = IceConnectionState::Closed;
        self.dtls_state = DtlsTransportState::Closed;
        self.set_signaling_state(SignalingState::Closed);
        self.recompute_connection_state();
    }

    fn save_rollback(&mut self) {
        self.rollback = Some(RollbackSnapshot {
            signaling_state: self.signaling_state,
            current_local: self.current_local.clone(),
            current_remote: self.current_remote.clone(),
            transceivers: self.transceivers.clone(),
        });
    }

    fn apply_rollback(&mut self) {
        if let Some(snap) = self.rollback.take() {
            self.current_local = snap.current_local;
            self.current_remote = snap.current_remote;
            let mut restored = snap.transceivers;
            for tr in &mut restored {
                if let Some(app) = self.transceivers.iter().find(|app| app.id == tr.id) {
                    tr.sender.track = app.sender.track.clone();
                    tr.direction = app.direction;
                    tr.stopped = app.stopped;
                }
            }
            self.transceivers = restored;
            self.pending_local = None;
            self.pending_remote = None;
            self.set_signaling_state(snap.signaling_state);
        } else {
            self.pending_local = None;
            self.pending_remote = None;
            self.set_signaling_state(SignalingState::Stable);
        }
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

//! What script reads of `RTCIceTransport`, `RTCDtlsTransport` and `RTCSctpTransport`, and of the
//! sources of an `RTCRtpReceiver`. A connection has one of each: everything is bundled.

use super::{sdp, RtcPeerConnection, SignalingState};
use crate::{
    candidate::{CandidateFields, CandidateInfo},
    paths::LocalCandidate,
    peer_state::{DtlsTransportState, IceCandidateInit, SctpTransportState},
    stats::{wall_ms, TransportStats},
};
use makepad_webrtc::ice_full::{CandidateKind, IceCandidate, IceRole};

/// Sources a receiver heard nothing of for this long are left out.
const SOURCE_LIFE_MS: f64 = 10_000.0;

/// What the transport thread told about the SCTP association.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Sctp {
    pub state: SctpTransportState,
    pub streams: Option<u16>,
}

/// The members of an `RTCSctpTransport`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SctpTransportInfo {
    pub state: SctpTransportState,
    pub max_message_size: usize,
    /// Known once connected.
    pub max_channels: Option<u16>,
}

/// W3C `RTCIceParameters`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IceParameters {
    pub username_fragment: String,
    pub password: String,
}

/// W3C `RTCIceCandidatePair`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidatePair {
    pub local: CandidateInfo,
    pub remote: CandidateInfo,
}

/// W3C `RTCRtpSynchronizationSource`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SynchronizationSource {
    pub source: u32,
    /// Milliseconds since the Unix epoch.
    pub timestamp: f64,
    pub rtp_timestamp: u32,
    /// 1.0 is the loudest there can be. Known if the sender says it.
    pub audio_level: Option<f64>,
}

impl RtcPeerConnection {
    /// Whether the sender and receiver of a transceiver have a transport: from the local
    /// description on that has their section.
    pub fn has_transport(&self, transceiver_id: u64) -> bool {
        let mid = self.transceivers.iter().chain(&self.removed).find(|t| t.id == transceiver_id).and_then(|t| t.mid.as_deref());
        let local = [&self.descriptions.pending_local, &self.descriptions.current_local];
        mid.is_some_and(|mid| local.into_iter().flatten().any(|d| d.sdp.section(mid).is_some_and(|(m, _)| m.port != 0)))
    }

    /// W3C `pc.sctp`: while a description that has data channels is pending, or both sides have them.
    pub fn sctp_transport(&self) -> Option<SctpTransportInfo> {
        let d = &self.descriptions;
        let [current, pending] = [[&d.current_local, &d.current_remote], [&d.pending_local, &d.pending_remote]]
            .map(|pair| pair.map(|d| d.as_ref().is_some_and(|d| d.sdp.data().is_some())));
        if current != [true; 2] && pending == [false; 2] { return None; }
        let closed = self.signaling_state == SignalingState::Closed;
        Some(SctpTransportInfo {
            state: if closed { SctpTransportState::Closed } else { self.sctp.state },
            max_message_size: self.max_message_size(), max_channels: self.sctp.streams,
        })
    }

    pub fn dtls_transport_state(&self) -> DtlsTransportState { self.dtls_state }

    /// W3C `dtlsTransport.getRemoteCertificates()`, in DER: empty until the handshake is over.
    pub fn remote_certificates(&self) -> Vec<Vec<u8>> {
        if !matches!(self.dtls_state, DtlsTransportState::Connected | DtlsTransportState::Closed) { return Vec::new(); }
        self.transport_stats.borrow_mut().latest().remote_certificate.iter().cloned().collect()
    }

    /// W3C `RTCIceRole`.
    pub fn ice_role(&self) -> &'static str { self.ice_role_of(self.transport_stats.borrow_mut().latest()) }

    pub(super) fn ice_role_of(&self, stats: &TransportStats) -> &'static str {
        // Only an answer settles who is who.
        if self.dtls_client.is_none() { return "unknown"; }
        match stats.ice_role.filter(|_| !stats.pairs.is_empty()).or(self.ice_role) {
            Some(IceRole::Controlled) => "controlled",
            Some(IceRole::Controlling) => "controlling",
            None => "unknown",
        }
    }

    pub fn local_ice_parameters(&self) -> Option<IceParameters> {
        let sdp = &self.descriptions.local()?.sdp;
        Some(IceParameters { username_fragment: sdp.ufrag()?.into(), password: sdp.pwd()?.into() })
    }

    pub fn remote_ice_parameters(&self) -> Option<IceParameters> {
        let sdp = &self.descriptions.remote()?.sdp;
        Some(IceParameters { username_fragment: sdp.ufrag()?.into(), password: sdp.pwd()?.into() })
    }

    /// The candidates script heard of in `icecandidate` events.
    pub fn local_ice_candidates(&self) -> Vec<CandidateInfo> { self.local_candidates.iter().map(|c| self.local_candidate_info(c)).collect() }

    /// The candidates the remote description has, with those `addIceCandidate` added to it.
    pub fn remote_ice_candidates(&self) -> Vec<CandidateInfo> {
        let Some(remote) = self.descriptions.remote() else { return Vec::new() };
        sdp::candidates_of(&remote.desc.sdp, &remote.sdp)
    }

    /// W3C `iceTransport.getSelectedCandidatePair()`.
    pub fn selected_candidate_pair(&self) -> Option<CandidatePair> {
        let mut counted = self.transport_stats.borrow_mut();
        let stats = counted.latest();
        let pair = stats.pairs.iter().find(|p| p.selected)?;
        let local = stats.local_candidate_of(pair)?;
        let remote = self.remote_ice_candidates().into_iter().find(|c| {
            IceCandidate::parse_sdp(&c.init.candidate).is_some_and(|c| {
                c.kind == pair.info.remote.kind && c.mdns_host == pair.info.remote.mdns_host && c.addr.port() == pair.info.remote.addr.port()
                    && (c.mdns_host.is_some() || c.addr.ip() == pair.info.remote.addr.ip())
            })
        });
        // One that only the checks found: its address stays a secret of the engine.
        let remote = remote.unwrap_or_else(|| CandidateInfo {
            init: IceCandidateInit { candidate: String::new(), username_fragment: self.remote_ufrag.clone(), ..self.transport_section() },
            fields: CandidateFields {
                foundation: Some(pair.info.remote.foundation.clone()), component: Some("rtp"), priority: Some(pair.info.remote.priority),
                protocol: Some("udp"), port: Some(pair.info.remote.addr.port()), kind: Some(CandidateKind::Prflx.as_sdp()),
                username_fragment: self.remote_ufrag.clone(), ..CandidateFields::default()
            },
        });
        Some(CandidatePair { local: self.local_candidate_info(local), remote })
    }

    fn local_candidate_info(&self, c: &LocalCandidate) -> CandidateInfo {
        let ufrag = self.gathering_ufrag();
        let candidate = sdp::candidate_line(&c.candidate, &ufrag, self.hide_addresses);
        let fields = CandidateFields {
            relay_protocol: (c.candidate.kind == CandidateKind::Relay).then_some("udp"), url: c.url.clone(), ..CandidateFields::parse(&candidate)
        };
        CandidateInfo { init: IceCandidateInit { candidate, username_fragment: Some(ufrag), ..self.transport_section() }, fields }
    }

    /// A candidate for the section whose transport the others share, yet without its contents.
    pub(super) fn transport_section(&self) -> IceCandidateInit {
        let (index, mid) = self.descriptions.local().and_then(|d| d.sdp.transport())
            .map_or((0, "0".to_string()), |(i, m)| (i, m.mid.clone()));
        IceCandidateInit { candidate: String::new(), sdp_mid: Some(mid), sdp_mline_index: Some(index as u16), username_fragment: None }
    }

    /// W3C `receiver.getSynchronizationSources()`.
    pub fn synchronization_sources(&self, receiver_id: u64) -> Vec<SynchronizationSource> {
        let mut counted = self.transport_stats.borrow_mut();
        let stats = counted.latest();
        let t = self.transceivers.iter().find(|t| t.receiver.id == receiver_id);
        let Some(i) = t.and_then(|t| stats.inbound(t.mid.as_deref()?)).filter(|i| i.packets_received != 0) else { return Vec::new() };
        let timestamp = stats.wall(i.last_packet_s);
        if wall_ms() - timestamp > SOURCE_LIFE_MS { return Vec::new(); }
        // RFC 6464: 127 is digital silence.
        let level = |dbov: u8| if dbov >= 127 { 0.0 } else { 10f64.powf(-f64::from(dbov) / 20.0) };
        vec![SynchronizationSource { source: i.ssrc, timestamp, rtp_timestamp: i.last_timestamp, audio_level: i.audio_level.map(level) }]
    }
}

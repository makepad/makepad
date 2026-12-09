//! Per-`RTCPeerConnection` background I/O transport actor.
//! Runs on a dedicated idle-parked UDP thread (`8 ms` socket timeout, zero busy-spin),
//! demultiplexing RFC 7983 traffic across `IceFull`, `TurnClient`, pure-Rust `dtls12`,
//! WebRTC `Sctp` + `DataChannelManager`, and mandatory-SRTP `RtpMux` + `MediaPipeline`.

use crate::{
    datachannel::{DataChannelCounters, DataChannelManager},
    media_pipe::MediaPipeline,
    peer_state::{
        DataChannelId, DataChannelInit, DataChannelPayload, DtlsTransportState,
        IceConnectionState, IceGatheringState, RtcEvent, RtcStatEntry, RtcStatsReport,
    },
    privacy::{
        filter_local_candidate, is_resolved_server_ip_allowed, IceServerScheme, ParsedIceServer,
    },
    stream::{LiveAudioTrackSource, LiveVideoTrackSource, MediaStreamTrack, TrackKind},
};
use makepad_network::tls::os_random;
use makepad_web_types::rtc::IcePrivacyPolicy;
use makepad_webrtc::{
    dtls12::{Client as DtlsClient, DtlsEvent, DtlsServer, ServerIdentity},
    ice_full::{
        is_target_allowed, CandidateKind, IceAgentState, IceCandidate, IceFull, IceRole,
        IceSecurityPolicy,
    },
    mdns::MdnsResolver,
    rtp_mux::{MediaKindKind, RtpMux, TransceiverConfig},
    sctp::Sctp,
    turn::{TurnClient, TurnInput},
};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket},
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_UDP_RX_BURST_PER_TICK: usize = 256;
const CMD_CHANNEL_CAP: usize = 512;
const EVENT_CHANNEL_CAP: usize = 1024;

pub enum TransportCmd {
    StartGathering {
        servers: Vec<(ParsedIceServer, Option<String>, Option<String>)>,
    },
    SetIceRole(IceRole),
    SetRemoteIce {
        ufrag: String,
        pwd: String,
    },
    AddRemoteCandidate(IceCandidate),
    RemoteEndOfCandidates,
    ConfigureDtls {
        remote_fingerprint: [u8; 32],
        is_client: Option<bool>,
    },
    UpsertTransceiver {
        config: TransceiverConfig,
        local_video: Option<Arc<MediaStreamTrack>>,
        local_audio: Option<Arc<MediaStreamTrack>>,
        remote_video: Option<Arc<LiveVideoTrackSource>>,
        remote_audio: Option<Arc<LiveAudioTrackSource>>,
    },
    CreateDataChannel {
        id: DataChannelId,
        label: String,
        init: DataChannelInit,
        counters: Arc<DataChannelCounters>,
    },
    SendDataChannel {
        id: DataChannelId,
        payload: DataChannelPayload,
    },
    CloseDataChannel {
        id: DataChannelId,
    },
    Shutdown,
}

pub enum TransportEvent {
    IceGathering(IceGatheringState),
    IceConnection(IceConnectionState),
    DtlsState(DtlsTransportState),
    LocalCandidate(Option<IceCandidate>),
    Rtc(RtcEvent),
}

enum DtlsEndpoint {
    Client(DtlsClient),
    Server(DtlsServer),
}

impl DtlsEndpoint {
    fn state(&self) -> DtlsEvent {
        match self {
            Self::Client(c) => c.state(),
            Self::Server(s) => s.state(),
        }
    }
    fn srtp_keys(&self) -> Option<makepad_webrtc::srtp::SrtpKeys> {
        match self {
            Self::Client(c) => c.srtp_keys(),
            Self::Server(s) => s.srtp_keys(),
        }
    }
    fn transmit(&mut self) -> Option<Vec<u8>> {
        match self {
            Self::Client(c) => c.transmit(),
            Self::Server(s) => s.transmit(),
        }
    }
    fn read(&mut self) -> Option<Vec<u8>> {
        match self {
            Self::Client(c) => c.read(),
            Self::Server(s) => s.read(),
        }
    }
    fn receive(&mut self, pkt: &[u8], now_ms: u64) -> bool {
        match self {
            Self::Client(c) => c.receive(pkt, now_ms).is_ok(),
            Self::Server(s) => s.receive(pkt, now_ms).is_ok(),
        }
    }
    fn timeout(&mut self, now_ms: u64) {
        match self {
            Self::Client(c) => { let _ = c.timeout(now_ms); }
            Self::Server(s) => { let _ = s.timeout(now_ms); }
        }
    }
    fn write(&mut self, data: &[u8]) -> bool {
        match self {
            Self::Client(c) => c.write(data).is_ok(),
            Self::Server(s) => s.write(data).is_ok(),
        }
    }
    fn close(&mut self) {
        match self {
            Self::Client(c) => c.close(),
            Self::Server(s) => s.close(),
        }
    }
}

pub struct TransportInit {
    pub local_ufrag: String,
    pub local_pwd: String,
    pub tie_breaker: u64,
    pub identity: ServerIdentity,
    pub ice_security: IceSecurityPolicy,
    pub ice_privacy: IcePrivacyPolicy,
    pub has_media_grant: bool,
    pub relay_only: bool,
}

pub struct TransportHandle {
    tx: SyncSender<TransportCmd>,
    rx: Receiver<TransportEvent>,
    stats: Arc<Mutex<RtcStatsReport>>,
    join: Option<JoinHandle<()>>,
    local_addr: Option<SocketAddr>,
}

impl TransportHandle {
    pub fn spawn(init: TransportInit) -> Result<Self, String> {
        let bind_addr = if init.ice_security.allow_loopback_ice && !init.ice_security.allow_private_ice {
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        } else {
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        };
        let socket = UdpSocket::bind(bind_addr).map_err(|e| format!("UDP bind failed: {e}"))?;
        let local_addr = socket.local_addr().ok();
        let _ = socket.set_read_timeout(Some(Duration::from_millis(8)));

        let (cmd_tx, cmd_rx) = mpsc::sync_channel(CMD_CHANNEL_CAP);
        let (ev_tx, ev_rx) = mpsc::sync_channel(EVENT_CHANNEL_CAP);
        let stats = Arc::new(Mutex::new(RtcStatsReport::default()));
        let stats_actor = Arc::clone(&stats);

        let join = thread::Builder::new()
            .name("makepad-webrtc-io".into())
            .spawn(move || {
                let mut actor = TransportActor::new(socket, local_addr, init, cmd_rx, ev_tx, stats_actor);
                actor.run();
            })
            .map_err(|e| format!("spawn transport actor failed: {e}"))?;

        Ok(Self {
            tx: cmd_tx,
            rx: ev_rx,
            stats,
            join: Some(join),
            local_addr,
        })
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    pub fn send(&self, cmd: TransportCmd) -> bool {
        self.tx.try_send(cmd).is_ok()
    }

    pub fn drain_events(&self) -> Vec<TransportEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn stats_snapshot(&self) -> RtcStatsReport {
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.try_send(TransportCmd::Shutdown);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TransportHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct TransportActor {
    socket: UdpSocket,
    local_addr: Option<SocketAddr>,
    start: Instant,
    identity: ServerIdentity,
    ice_security: IceSecurityPolicy,
    ice_privacy: IcePrivacyPolicy,
    has_media_grant: bool,
    relay_only: bool,
    ice: IceFull,
    mdns: MdnsResolver,
    turns: Vec<TurnClient>,
    dtls: Option<DtlsEndpoint>,
    dtls_is_client: Option<bool>,
    remote_fingerprint: Option<[u8; 32]>,
    dtls_opened: bool,
    sctp: Option<Sctp>,
    dc_mgr: DataChannelManager,
    rtp_mux: Option<RtpMux>,
    pending_transceivers: Vec<TransceiverConfig>,
    media_pipe: MediaPipeline,
    gathering_started: bool,
    gathering_complete: bool,
    gathering_deadline_ms: u64,
    last_ice_state: IceConnectionState,
    last_dtls_state: DtlsTransportState,
    last_periodic_ms: u64,
    last_stats_ms: u64,
    cmd_rx: Receiver<TransportCmd>,
    ev_tx: SyncSender<TransportEvent>,
    stats: Arc<Mutex<RtcStatsReport>>,
    running: bool,
}

impl TransportActor {
    fn new(
        socket: UdpSocket,
        local_addr: Option<SocketAddr>,
        init: TransportInit,
        cmd_rx: Receiver<TransportCmd>,
        ev_tx: SyncSender<TransportEvent>,
        stats: Arc<Mutex<RtcStatsReport>>,
    ) -> Self {
        let ice = IceFull::new(
            IceRole::Controlling,
            init.local_ufrag,
            init.local_pwd,
            init.tie_breaker,
            init.ice_security,
        );
        Self {
            socket,
            local_addr,
            start: Instant::now(),
            identity: init.identity,
            ice_security: init.ice_security,
            ice_privacy: init.ice_privacy,
            has_media_grant: init.has_media_grant,
            relay_only: init.relay_only,
            ice,
            mdns: MdnsResolver::new(),
            turns: Vec::new(),
            dtls: None,
            dtls_is_client: None,
            remote_fingerprint: None,
            dtls_opened: false,
            sctp: None,
            dc_mgr: DataChannelManager::new(100_000),
            rtp_mux: None,
            pending_transceivers: Vec::new(),
            media_pipe: MediaPipeline::default(),
            gathering_started: false,
            gathering_complete: false,
            gathering_deadline_ms: 0,
            last_ice_state: IceConnectionState::New,
            last_dtls_state: DtlsTransportState::New,
            last_periodic_ms: 0,
            last_stats_ms: 0,
            cmd_rx,
            ev_tx,
            stats,
            running: true,
        }
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn emit(&self, ev: TransportEvent) {
        let _ = self.ev_tx.try_send(ev);
    }

    fn run(&mut self) {
        let mut rx_buf = [0u8; 2048];
        while self.running {
            let now_ms = self.now_ms();
            self.drain_commands(now_ms);
            if !self.running {
                break;
            }

            // Receive up to MAX_UDP_RX_BURST_PER_TICK datagrams (first blocks up to 8 ms).
            let _ = self.socket.set_nonblocking(false);
            let _ = self.socket.set_read_timeout(Some(Duration::from_millis(8)));
            for burst in 0..MAX_UDP_RX_BURST_PER_TICK {
                if burst == 1 {
                    let _ = self.socket.set_nonblocking(true);
                }
                match self.socket.recv_from(&mut rx_buf) {
                    Ok((n, from)) if n > 0 => {
                        let t = self.now_ms();
                        self.handle_udp(&rx_buf[..n], from, t);
                    }
                    _ => break,
                }
            }

            let now_ms = self.now_ms();
            self.tick(now_ms);
        }
        self.teardown();
    }

    fn drain_commands(&mut self, now_ms: u64) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                TransportCmd::StartGathering { servers } => self.start_gathering(servers, now_ms),
                TransportCmd::SetIceRole(role) => {
                    if self.ice.state() == IceAgentState::New {
                        self.ice.set_role(role);
                    }
                }
                TransportCmd::SetRemoteIce { ufrag, pwd } => {
                    self.ice.set_remote_credentials(ufrag, pwd);
                }
                TransportCmd::AddRemoteCandidate(mut cand) => {
                    if let Some(host) = &cand.mdns_host {
                        if let Some(ip) = self.mdns.lookup(host) {
                            cand.addr.set_ip(ip);
                            cand.mdns_host = None;
                        } else {
                            self.mdns.query_remote(host);
                            continue;
                        }
                    }
                    let _ = self.ice.add_remote_candidate(cand);
                }
                TransportCmd::RemoteEndOfCandidates => self.ice.end_of_remote_candidates(),
                TransportCmd::ConfigureDtls { remote_fingerprint, is_client } => {
                    self.remote_fingerprint = Some(remote_fingerprint);
                    if let Some(client_flag) = is_client {
                        self.dtls_is_client = Some(client_flag);
                        self.dc_mgr.set_dtls_role(client_flag);
                    }
                }
                TransportCmd::UpsertTransceiver {
                    config,
                    local_video,
                    local_audio,
                    remote_video,
                    remote_audio,
                } => {
                    let mid = config.mid.clone();
                    if let Some(mux) = self.rtp_mux.as_mut() {
                        mux.upsert_transceiver(config.clone());
                    }
                    self.pending_transceivers.retain(|c| c.mid != mid);
                    self.pending_transceivers.push(config);
                    if let Some(v) = local_video {
                        self.media_pipe.set_video_sender(mid.clone(), Some(v));
                    }
                    if let Some(a) = local_audio {
                        self.media_pipe.set_audio_sender(mid.clone(), Some(a));
                    }
                    if let Some(rv) = remote_video {
                        self.media_pipe.ensure_video_receiver(mid.clone(), rv);
                    }
                    if let Some(ra) = remote_audio {
                        self.media_pipe.ensure_audio_receiver(mid, ra);
                    }
                }
                TransportCmd::CreateDataChannel { id, label, init, counters } => {
                    let mut out = Vec::new();
                    self.dc_mgr.register_local(
                        id,
                        label,
                        init,
                        counters,
                        self.sctp.as_mut(),
                        now_ms,
                        &mut out,
                    );
                    for ev in out {
                        self.emit(TransportEvent::Rtc(ev));
                    }
                }
                TransportCmd::SendDataChannel { id, payload } => {
                    self.dc_mgr.send(id, payload, self.sctp.as_mut(), now_ms);
                }
                TransportCmd::CloseDataChannel { id } => {
                    let mut out = Vec::new();
                    self.dc_mgr.close_channel(id, self.sctp.as_mut(), &mut out);
                    for ev in out {
                        self.emit(TransportEvent::Rtc(ev));
                    }
                }
                TransportCmd::Shutdown => {
                    self.running = false;
                    return;
                }
            }
        }
    }

    fn start_gathering(
        &mut self,
        servers: Vec<(ParsedIceServer, Option<String>, Option<String>)>,
        now_ms: u64,
    ) {
        if self.gathering_started {
            return;
        }
        self.gathering_started = true;
        self.emit(TransportEvent::IceGathering(IceGatheringState::Gathering));

        // 1. Emit filtered local host candidate (obfuscating/suppressing LAN IPs per privacy policy).
        if !self.relay_only {
            if let Some(addr) = self.local_addr {
                let raw = IceCandidate::new(CandidateKind::Host, addr, 65535);
                let mdns_name = if self.ice_privacy == IcePrivacyPolicy::MdnsOrRelayUntilPermission
                    && !self.has_media_grant
                    && !addr.ip().is_loopback()
                {
                    self.mdns.register_local(addr.ip())
                } else {
                    None
                };
                if let Some(filtered) = filter_local_candidate(
                    &raw,
                    self.ice_privacy,
                    self.has_media_grant,
                    mdns_name,
                    self.ice_security.allow_loopback_ice,
                ) {
                    self.ice.add_local_candidate(raw);
                    self.emit(TransportEvent::LocalCandidate(Some(filtered)));
                }
            }
        }

        // 2. Configure SSRF-validated STUN / TURN servers.
        let mut async_probes = false;
        for (srv, user, pass) in servers {
            let resolved = (srv.host.as_str(), srv.port)
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| {
                    it.find(|a| is_resolved_server_ip_allowed(a.ip(), a.port(), &self.ice_security))
                });
            let Some(addr) = resolved else {
                continue;
            };
            match srv.scheme {
                IceServerScheme::Stun if !self.relay_only => {
                    if self.ice.add_stun_server(addr) {
                        async_probes = true;
                    }
                }
                IceServerScheme::Turn => {
                    if let Ok(mut tc) = TurnClient::new(
                        addr,
                        user.unwrap_or_default(),
                        pass.unwrap_or_default(),
                        self.ice_security,
                    ) {
                        tc.allocate(now_ms);
                        self.turns.push(tc);
                        async_probes = true;
                    }
                }
                _ => {}
            }
        }

        if async_probes {
            self.gathering_deadline_ms = now_ms.saturating_add(1500);
        } else {
            self.gathering_complete = true;
            self.emit(TransportEvent::LocalCandidate(None));
            self.emit(TransportEvent::IceGathering(IceGatheringState::Complete));
        }
    }

    fn send_udp(&self, to: SocketAddr, data: &[u8]) {
        if is_target_allowed(to, &self.ice_security) {
            let _ = self.socket.send_to(data, to);
        }
    }

    fn handle_udp(&mut self, data: &[u8], from: SocketAddr, now_ms: u64) {
        // Check TURN server packets first.
        for i in 0..self.turns.len() {
            if self.turns[i].server() == from {
                match self.turns[i].receive(data, now_ms) {
                    TurnInput::Allocated(relayed) => {
                        let cand = IceCandidate::new(CandidateKind::Relay, relayed, 65535);
                        self.ice.add_local_candidate(cand.clone());
                        self.emit(TransportEvent::LocalCandidate(Some(cand)));
                    }
                    TurnInput::PeerData { peer, data: inner } => {
                        self.dispatch_rfc7983(&inner, peer, now_ms);
                    }
                    _ => {}
                }
                return;
            }
        }
        self.dispatch_rfc7983(data, from, now_ms);
    }

    /// RFC 7983 packet demultiplexing on first byte `b`:
    /// 0..=3 STUN, 16..=19 ZRTP (drop), 20..=63 DTLS 1.2, 64..=79 TURN ChannelData, 128..=191 SRTP/SRTCP.
    fn dispatch_rfc7983(&mut self, data: &[u8], from: SocketAddr, now_ms: u64) {
        let Some(&first) = data.first() else { return; };
        match first {
            0..=3 => {
                self.ice.receive_stun(data, from, now_ms);
                for srflx in self.ice.take_discovered_srflx() {
                    if let Some(filtered) = filter_local_candidate(
                        &srflx,
                        self.ice_privacy,
                        self.has_media_grant,
                        None,
                        self.ice_security.allow_loopback_ice,
                    ) {
                        self.emit(TransportEvent::LocalCandidate(Some(filtered)));
                    }
                }
            }
            16..=19 => {} // ZRTP: drop
            20..=63 => {
                // Ensure DTLS starts on passive/server side if peer initiates right after nomination.
                self.maybe_start_dtls(now_ms);
                if let Some(dtls) = self.dtls.as_mut() {
                    let ok = dtls.receive(data, now_ms);
                    if ok {
                        self.ice.note_authenticated_traffic(from, now_ms);
                    }
                    while let Some(app) = dtls.read() {
                        if let Some(sctp) = self.sctp.as_mut() {
                            sctp.receive(&app, now_ms);
                        }
                    }
                }
            }
            64..=79 => {} // Stray ChannelData from non-TURN source: drop
            128..=191 => {
                let now_s = now_ms as f64 / 1000.0;
                if let Some(mux) = self.rtp_mux.as_mut() {
                    let events = mux.receive_packet(data, now_s);
                    if !events.is_empty() {
                        self.ice.note_authenticated_traffic(from, now_ms);
                    }
                    for ev in events {
                        self.media_pipe.handle_mux_event(ev, now_ms);
                    }
                }
            }
            _ => {}
        }
    }

    fn maybe_start_dtls(&mut self, now_ms: u64) {
        if self.dtls.is_some() {
            return;
        }
        let (Some(_nom), Some(fp), Some(is_client)) = (
            self.ice.nominated_remote(),
            self.remote_fingerprint,
            self.dtls_is_client,
        ) else {
            return;
        };
        let ep = if is_client {
            DtlsClient::with_identity(fp, &self.identity, true, now_ms).map(DtlsEndpoint::Client)
        } else {
            DtlsServer::with_remote_fingerprint(&self.identity, fp, now_ms).map(DtlsEndpoint::Server)
        };
        match ep {
            Ok(endpoint) => {
                self.dtls = Some(endpoint);
                self.update_dtls_state(DtlsTransportState::Connecting);
            }
            Err(_) => {
                self.update_dtls_state(DtlsTransportState::Failed);
            }
        }
    }

    fn update_ice_state(&mut self, st: IceAgentState) {
        let mapped = match st {
            IceAgentState::New => IceConnectionState::New,
            IceAgentState::Checking => IceConnectionState::Checking,
            IceAgentState::Connected => IceConnectionState::Connected,
            IceAgentState::Completed => IceConnectionState::Completed,
            IceAgentState::Disconnected => IceConnectionState::Disconnected,
            IceAgentState::Failed => IceConnectionState::Failed,
        };
        if mapped != self.last_ice_state {
            self.last_ice_state = mapped;
            self.emit(TransportEvent::IceConnection(mapped));
        }
    }

    fn update_dtls_state(&mut self, st: DtlsTransportState) {
        if st != self.last_dtls_state {
            self.last_dtls_state = st;
            self.emit(TransportEvent::DtlsState(st));
        }
    }

    fn tick(&mut self, now_ms: u64) {
        // 1. Poll mDNS & ICE outbound checks + TURN retransmits.
        let _ = self.mdns.poll();
        for _ in 0..8 {
            let Some((to, pkt)) = self.ice.poll_transmit(now_ms) else { break; };
            self.send_udp(to, &pkt);
        }
        for i in 0..self.turns.len() {
            let srv = self.turns[i].server();
            while let Some(pkt) = self.turns[i].poll_transmit(now_ms) {
                self.send_udp(srv, &pkt);
            }
        }
        if self.gathering_started && !self.gathering_complete && now_ms >= self.gathering_deadline_ms {
            self.gathering_complete = true;
            self.emit(TransportEvent::LocalCandidate(None));
            self.emit(TransportEvent::IceGathering(IceGatheringState::Complete));
        }
        self.update_ice_state(self.ice.state());

        // 2. Start & pump DTLS 1.2 handshake once ICE nominates a remote address.
        self.maybe_start_dtls(now_ms);
        let nominated = self.ice.nominated_remote();
        if let Some(dtls) = self.dtls.as_mut() {
            dtls.timeout(now_ms);
            while let Some(pkt) = dtls.transmit() {
                if let Some(to) = nominated {
                    if is_target_allowed(to, &self.ice_security) {
                        let _ = self.socket.send_to(&pkt, to);
                    }
                }
            }
            match dtls.state() {
                DtlsEvent::Open if !self.dtls_opened => {
                    self.dtls_opened = true;
                    let Some(keys) = dtls.srtp_keys() else {
                        self.update_dtls_state(DtlsTransportState::Failed);
                        return;
                    };
                    if let Ok(mut mux) = RtpMux::new(&keys) {
                        for cfg in &self.pending_transceivers {
                            mux.upsert_transceiver(cfg.clone());
                        }
                        self.rtp_mux = Some(mux);
                    }
                    let is_client = self.dtls_is_client.unwrap_or(false);
                    let sctp = if is_client {
                        let mut r8 = [0u8; 8];
                        let _ = os_random(&mut r8);
                        Sctp::initiator_webrtc(5000, 5000, r8, now_ms)
                    } else {
                        let mut key = [0u8; 32];
                        let _ = os_random(&mut key);
                        Sctp::responder_webrtc(5000, key, now_ms)
                    };
                    self.sctp = Some(sctp);
                    self.update_dtls_state(DtlsTransportState::Connected);
                }
                DtlsEvent::Closed(_) => {
                    self.update_dtls_state(DtlsTransportState::Failed);
                }
                _ => {}
            }
        }

        // 3. Drive SCTP + DataChannels over encrypted DTLS.
        if let (Some(sctp), Some(dtls)) = (self.sctp.as_mut(), self.dtls.as_mut()) {
            let mut dc_events = Vec::new();
            while let Some(ev) = sctp.poll_rich() {
                self.dc_mgr.handle_sctp_event(ev, sctp, now_ms, &mut dc_events);
            }
            self.dc_mgr.drain_all_pending_sends(sctp, now_ms);
            self.dc_mgr.sync_buffered_amounts(sctp, &mut dc_events);
            for ev in dc_events {
                let _ = self.ev_tx.try_send(TransportEvent::Rtc(ev));
            }
            for _ in 0..64 {
                let Some(pkt) = sctp.transmit(now_ms) else { break; };
                if !dtls.write(&pkt) {
                    break;
                }
            }
            while let Some(dgram) = dtls.transmit() {
                if let Some(to) = nominated {
                    if is_target_allowed(to, &self.ice_security) {
                        let _ = self.socket.send_to(&dgram, to);
                    }
                }
            }
        }

        // 4. Drive H.264/Opus encoders & RTCP feedback over mandatory SRTP.
        if let (Some(mux), Some(to)) = (self.rtp_mux.as_mut(), nominated) {
            let media_pkts = self.media_pipe.step_senders(now_ms, mux);
            for pkt in media_pkts {
                if is_target_allowed(to, &self.ice_security) {
                    let _ = self.socket.send_to(&pkt, to);
                }
            }
            if now_ms.saturating_sub(self.last_periodic_ms) >= 50 {
                self.last_periodic_ms = now_ms;
                let now_s = now_ms as f64 / 1000.0;
                for ev in mux.poll_periodic(now_s) {
                    self.media_pipe.handle_mux_event(ev, now_ms);
                }
            }
            while let Some(pkt) = mux.poll_transmit() {
                if is_target_allowed(to, &self.ice_security) {
                    let _ = self.socket.send_to(&pkt, to);
                }
            }
        }

        // 5. Publish stats snapshot every 50 ms.
        if now_ms.saturating_sub(self.last_stats_ms) >= 50 {
            self.last_stats_ms = now_ms;
            self.publish_stats(now_ms);
        }
    }

    fn publish_stats(&self, now_ms: u64) {
        let mut entries = Vec::new();
        let ice_s = self.ice.stats();
        entries.push(RtcStatEntry::CandidatePair {
            id: "candidate-pair-0".into(),
            state: format!("{:?}", self.ice.state()).to_ascii_lowercase(),
            nominated: ice_s.nominated_remote.is_some(),
            bytes_sent: ice_s.bytes_sent,
            bytes_received: ice_s.bytes_received,
            current_round_trip_time: ice_s.current_rtt_ms.map(|ms| ms as f64 / 1000.0),
            available_outgoing_bitrate: None,
        });
        entries.push(RtcStatEntry::Transport {
            id: "transport-0".into(),
            dtls_state: self.last_dtls_state,
            bytes_sent: ice_s.bytes_sent,
            bytes_received: ice_s.bytes_received,
        });
        if let Some(mux) = &self.rtp_mux {
            let snap = mux.stats_snapshot();
            for o in snap.outbound {
                entries.push(RtcStatEntry::OutboundRtp {
                    id: format!("outbound-rtp-{}", o.mid),
                    kind: if o.kind == MediaKindKind::Video { TrackKind::Video } else { TrackKind::Audio },
                    ssrc: o.ssrc,
                    packets_sent: o.packets_sent,
                    bytes_sent: o.bytes_sent,
                    frames_encoded: o.frames_encoded,
                    keyframes_encoded: o.keyframes_encoded,
                });
            }
            for i in snap.inbound {
                entries.push(RtcStatEntry::InboundRtp {
                    id: format!("inbound-rtp-{}", i.mid),
                    kind: if i.kind == MediaKindKind::Video { TrackKind::Video } else { TrackKind::Audio },
                    ssrc: i.ssrc,
                    packets_received: i.packets_received,
                    packets_lost: i.packets_lost,
                    bytes_received: i.bytes_received,
                    frames_decoded: i.frames_decoded,
                    keyframes_decoded: i.keyframes_decoded,
                    jitter: i.jitter,
                });
            }
        }
        for dc in self.dc_mgr.stats_snapshot() {
            entries.push(RtcStatEntry::DataChannel {
                id: format!("data-channel-{}", dc.id.0),
                label: dc.label,
                state: dc.state,
                messages_sent: dc.messages_sent,
                bytes_sent: dc.bytes_sent,
                messages_received: dc.messages_received,
                bytes_received: dc.bytes_received,
            });
        }
        let mut guard = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        *guard = RtcStatsReport { timestamp_ms: now_ms, entries };
    }

    fn teardown(&mut self) {
        let now_ms = self.now_ms();
        let nominated = self.ice.nominated_remote();
        if let Some(dtls) = self.dtls.as_mut() {
            dtls.close();
            while let Some(pkt) = dtls.transmit() {
                if let Some(to) = nominated {
                    if is_target_allowed(to, &self.ice_security) {
                        let _ = self.socket.send_to(&pkt, to);
                    }
                }
            }
        }
        for i in 0..self.turns.len() {
            let srv = self.turns[i].server();
            self.turns[i].deallocate(now_ms);
            while let Some(pkt) = self.turns[i].poll_transmit(now_ms) {
                self.send_udp(srv, &pkt);
            }
        }
        let mut out = Vec::new();
        self.dc_mgr.close_all(&mut out);
        for ev in out {
            self.emit(TransportEvent::Rtc(ev));
        }
        self.update_dtls_state(DtlsTransportState::Closed);
    }
}

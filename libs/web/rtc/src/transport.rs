//! The I/O thread of one `RTCPeerConnection`. It owns the socket (see `paths`) and runs DTLS 1.2,
//! SCTP with the data channels, and SRTP with the media pipeline over the path ICE picks.
//!
//! Nothing here waits for script and script never waits for it: commands and events go through
//! bounded queues, and whoever finds one full keeps the rest, in order, for later.

use crate::{
    audio_codec::AudioCodec,
    datachannel::{DataChannelManager, DataChannelMeta},
    media_pipe::MediaPipeline,
    configuration::IceServer,
    paths::{IcePaths, LocalCandidate},
    peer_conn::{dtmf::Tone, parameters::RtpEncoding, stats::{wall_ms, TransportStats}},
    peer_state::{
        DataChannelId, DataChannelPayload, DtlsFailure, DtlsTransportState, IceConnectionState, IceGatheringState, RtcEvent,
        SctpTransportState,
    },
    sdp::SCTP_PORT,
    stream::{MediaStreamTrack, TrackKind},
    video_limits::VideoLimits,
};
use makepad_lock_free::{triple_buffer, Reader, Writer};
use makepad_network::tls::os_random;
use makepad_web_types::rtc::IcePrivacyPolicy;
use makepad_webrtc::{
    dtls12::{Client as DtlsClient, DtlsClose, DtlsEvent, DtlsServer, Fingerprints, ServerIdentity},
    ice_full::{IceAgentState, IceCandidate, IceRole, IceSecurityPolicy},
    rtp_mux::{RtpMux, TransceiverConfig},
    sctp::Sctp,
};
use std::{
    collections::VecDeque,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    sync::{
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const MAX_UDP_RX_BURST_PER_TICK: usize = 256;
const TICK: Duration = Duration::from_millis(8);
/// RFC 8445 section 8.3: for this long after the checks are done the peer may still ask for others.
const ICE_SETTLE_MS: u64 = 3_000;
const CMD_CHANNEL_CAP: usize = 512;
const EVENT_CHANNEL_CAP: usize = 1024;

pub(crate) enum TransportCmd {
    /// Events about candidates name the `round` they belong to.
    StartGathering {
        round: u32,
        servers: Vec<IceServer>,
        relay_only: bool,
    },
    SetIceRole(IceRole),
    /// Starts a new ICE generation; `SetRemoteIce` and fresh remote candidates follow.
    RestartIce {
        ufrag: String,
        pwd: String,
    },
    SetRemoteIce {
        ufrag: String,
        pwd: String,
    },
    AddRemoteCandidate(IceCandidate),
    RemoteEndOfCandidates,
    /// Without a fingerprint to hold the peer to, DTLS fails.
    ConfigureDtls {
        fingerprints: Fingerprints,
        is_client: bool,
    },
    /// Both sides want data channels.
    StartSctp {
        remote_port: u16,
    },
    UpsertTransceiver {
        config: TransceiverConfig,
        /// Where the media of the peer goes.
        receiver: Arc<MediaStreamTrack>,
        /// The payload types of the audio it may send.
        audio: Vec<(u8, AudioCodec)>,
        /// How long the media waits for what is late.
        hold_ms: u64,
    },
    /// What the sender of section `mid` sends from now on, and how.
    SetSender {
        mid: String,
        kind: TrackKind,
        track: Option<Arc<MediaStreamTrack>>,
        encodings: Vec<(RtpEncoding, VideoLimits)>,
        /// What audio is sent as, and the payload type of key presses.
        audio: Option<(AudioCodec, Option<u8>)>,
    },
    PlayTone {
        mid: String,
        tone: Tone,
    },
    /// What was sent for this section is over: the peer is told.
    EndStreams {
        mid: String,
    },
    /// The section is refused.
    RemoveTransceiver {
        mid: String,
    },
    CreateDataChannel(DataChannelMeta),
    AssignStream {
        id: DataChannelId,
        stream_id: u16,
    },
    SendDataChannel {
        id: DataChannelId,
        payload: DataChannelPayload,
    },
    CloseDataChannel {
        id: DataChannelId,
    },
}

pub(crate) enum TransportEvent {
    IceGathering(u32, IceGatheringState),
    IceConnection(IceConnectionState),
    DtlsState(DtlsTransportState),
    /// Why the state became `Failed`.
    DtlsFailed(DtlsFailure),
    /// With the number of streams, once that is agreed.
    SctpState(SctpTransportState, Option<u16>),
    SelectedPair,
    LocalCandidate(u32, LocalCandidate),
    ServerFailed(u32, ServerFailure),
    /// The peer opened a channel.
    RemoteChannel(DataChannelMeta),
    /// How many bytes of a channel's messages have been on the wire in all.
    Transmitted(DataChannelId, u64),
    /// Per-message storage released when the SCTP association accepts queued data.
    Submitted(DataChannelId, usize),
    Rtc(RtcEvent),
}

/// An ICE server that gave no candidate.
pub(crate) struct ServerFailure {
    pub url: String,
    /// Of STUN, or 701.
    pub code: u16,
    pub why: String,
    /// Where it was asked from, if script may know.
    pub local: Option<SocketAddr>,
}

enum DtlsEndpoint {
    Client(DtlsClient),
    Server(DtlsServer),
}

// The two DTLS roles expose the same datagram interface after construction.
macro_rules! dtls_methods {
    ($(fn $method:ident($this:ident: $receiver:ty $(, $arg:ident: $ty:ty)*) $(-> $out:ty)?;)*) => {
        $(fn $method($this: $receiver, $($arg: $ty),*) $(-> $out)? {
            match $this {
                Self::Client(client) => client.$method($($arg),*),
                Self::Server(server) => server.$method($($arg),*),
            }
        })*
    };
}

impl DtlsEndpoint {
    dtls_methods! {
        fn peer_certificate(self: &Self) -> Option<&[u8]>;
        fn state(self: &Self) -> DtlsEvent;
        fn srtp_keys(self: &Self) -> Option<makepad_webrtc::srtp::SrtpKeys>;
        fn transmit(self: &mut Self) -> Option<Vec<u8>>;
        fn read(self: &mut Self) -> Option<Vec<u8>>;
        fn receive(self: &mut Self, pkt: &[u8], now_ms: u64) -> Result<(), DtlsClose>;
        fn timeout(self: &mut Self, now_ms: u64) -> Result<(), DtlsClose>;
        fn write(self: &mut Self, data: &[u8]) -> Result<(), makepad_webrtc::dtls12::WriteError>;
        fn close(self: &mut Self);
    }

    fn flush(&mut self, paths: &mut IcePaths, now: u64) {
        while let Some(packet) = self.transmit() {
            paths.send(&packet, now);
        }
    }
}

pub(crate) struct TransportInit {
    pub max_channels: usize,
    pub local_ufrag: String,
    pub local_pwd: String,
    pub tie_breaker: u64,
    pub identity: Arc<ServerIdentity>,
    /// Names this side in RTCP.
    pub cname: String,
    pub ice_security: IceSecurityPolicy,
    pub ice_privacy: IcePrivacyPolicy,
    pub has_media_grant: bool,
    pub relay_only: bool,
}

/// The script side of the thread. Dropping it ends the connection without waiting for that.
pub(crate) struct TransportHandle {
    tx: SyncSender<TransportCmd>,
    /// Commands the thread has no room for yet.
    backlog: VecDeque<TransportCmd>,
    rx: Receiver<TransportEvent>,
}

impl TransportHandle {
    /// The numbers outlive the thread.
    pub fn spawn(init: TransportInit) -> Result<(Self, Reader<TransportStats>), String> {
        let loopback_only = init.ice_security.allow_loopback_ice && !init.ice_security.allow_private_ice;
        let ip = if loopback_only { Ipv4Addr::LOCALHOST } else { Ipv4Addr::UNSPECIFIED };
        let socket = UdpSocket::bind(SocketAddrV4::new(ip, 0)).map_err(|e| format!("UDP bind failed: {e}"))?;
        let _ = socket.set_read_timeout(Some(TICK));
        let (tx, cmd_rx) = mpsc::sync_channel(CMD_CHANNEL_CAP);
        let (ev_tx, rx) = mpsc::sync_channel(EVENT_CHANNEL_CAP);
        let (stats_tx, stats) = triple_buffer(TransportStats::default());
        thread::Builder::new()
            .name("makepad-webrtc-io".into())
            .spawn(move || TransportActor::new(socket, init, cmd_rx, ev_tx, stats_tx).run())
            .map_err(|e| format!("spawn transport actor failed: {e}"))?;
        Ok((Self { tx, backlog: VecDeque::new(), rx }, stats))
    }

    pub fn send(&mut self, cmd: impl Into<Option<TransportCmd>>) {
        self.backlog.extend(cmd.into());
        flush(&self.tx, &mut self.backlog);
    }

    pub fn drain_events(&mut self) -> Vec<TransportEvent> {
        flush(&self.tx, &mut self.backlog);
        self.rx.try_iter().collect()
    }
}

// Both sides keep a full channel's unsent tail, in order, for the next turn.
fn flush<T>(tx: &SyncSender<T>, pending: &mut VecDeque<T>) {
    while let Some(item) = pending.pop_front() {
        match tx.try_send(item) {
            Ok(()) => (),
            Err(TrySendError::Full(item)) => {
                pending.push_front(item);
                break;
            }
            Err(TrySendError::Disconnected(_)) => pending.clear(),
        }
    }
}

struct TransportActor {
    start: Instant,
    paths: IcePaths,
    identity: Arc<ServerIdentity>,
    cname: String,
    dtls: Option<DtlsEndpoint>,
    /// Of the certificates the peer may show, and whether we are the DTLS client.
    dtls_config: Option<(Fingerprints, bool)>,
    /// A handshake packet that came before the description it belongs to.
    early_dtls: Option<Vec<u8>>,
    /// The peer's SCTP port, once both sides want data channels.
    sctp_port: Option<u16>,
    sctp: Option<Sctp>,
    dc_mgr: DataChannelManager,
    rtp_mux: Option<RtpMux>,
    transceivers: Vec<TransceiverConfig>,
    media_pipe: MediaPipeline,
    ice_state: IceState,
    dtls_state: DtlsTransportState,
    last_periodic_ms: u64,
    next_stats_ms: u64,
    cmd_rx: Receiver<TransportCmd>,
    ev_tx: SyncSender<TransportEvent>,
    /// Events script has no room for yet.
    events: VecDeque<TransportEvent>,
    stats: Writer<TransportStats>,
}

impl TransportActor {
    fn new(
        socket: UdpSocket,
        init: TransportInit,
        cmd_rx: Receiver<TransportCmd>,
        ev_tx: SyncSender<TransportEvent>,
        stats: Writer<TransportStats>,
    ) -> Self {
        Self {
            start: Instant::now(), paths: IcePaths::new(socket, &init), identity: init.identity, cname: init.cname,
            dtls: None, dtls_config: None, early_dtls: None, sctp_port: None, sctp: None,
            dc_mgr: DataChannelManager::new(init.max_channels), rtp_mux: None, transceivers: Vec::new(),
            media_pipe: MediaPipeline::default(), ice_state: IceState { told: IceConnectionState::New, over_ms: None },
            dtls_state: DtlsTransportState::New, last_periodic_ms: 0, next_stats_ms: 50,
            cmd_rx, ev_tx, events: VecDeque::new(), stats,
        }
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn run(&mut self) {
        let mut rx_buf = vec![0u8; 20 + u16::MAX as usize];
        loop {
            // Whatever script asks for holds before the next packet is made.
            let (_, open) = self.drain_commands();
            // A closed connection listens to no microphone, but says what it was told to say.
            if !open { self.media_pipe = MediaPipeline::default(); }
            self.tick();
            if !open { break; }
            // What it asked for meanwhile does not wait for a packet to come in.
            let (worked, open) = self.drain_commands();
            self.paths.set_blocking(open && !worked);
            for burst in 0..MAX_UDP_RX_BURST_PER_TICK {
                if burst == 1 { self.paths.set_blocking(false); }
                let Some((n, from, stream)) = self.paths.recv(&mut rx_buf) else { break };
                let now = self.now_ms();
                self.handle_packet(&rx_buf[..n], from, stream, now);
            }
        }
        self.teardown();
    }

    /// Whether there were commands, and whether more can come.
    fn drain_commands(&mut self) -> (bool, bool) {
        let mut worked = false;
        loop {
            match self.cmd_rx.try_recv() {
                Ok(cmd) => self.handle_command(cmd),
                Err(TryRecvError::Empty) => return (worked, true),
                Err(TryRecvError::Disconnected) => return (worked, false),
            }
            worked = true;
        }
    }

    fn handle_command(&mut self, cmd: TransportCmd) {
        let now = self.now_ms();
        match cmd {
            TransportCmd::StartGathering { round, servers, relay_only } => self.paths.gather(round, servers, relay_only, now, &mut self.events),
            TransportCmd::SetIceRole(role) => self.paths.set_role(role),
            TransportCmd::RestartIce { ufrag, pwd } => self.paths.restart(ufrag, pwd, now),
            TransportCmd::SetRemoteIce { ufrag, pwd } => self.paths.set_remote(ufrag, pwd),
            TransportCmd::AddRemoteCandidate(cand) => self.paths.add_remote(cand, now),
            TransportCmd::RemoteEndOfCandidates => self.paths.end_remote(),
            TransportCmd::ConfigureDtls { fingerprints, is_client } => {
                if self.dtls_config.is_some() { self.drop_association(now); }
                self.dtls_config = Some((fingerprints, is_client));
            }
            TransportCmd::StartSctp { remote_port } => self.sctp_port = Some(remote_port),
            TransportCmd::UpsertTransceiver { config, receiver, audio, hold_ms } => {
                self.media_pipe.ensure_receiver(config.mid.clone(), &receiver, audio, hold_ms);
                if let Some(mux) = self.rtp_mux.as_mut() {
                    mux.upsert_transceiver(config.clone());
                    self.next_stats_ms = 0;
                }
                self.transceivers.retain(|c| c.mid != config.mid);
                self.transceivers.push(config);
            }
            TransportCmd::SetSender { mid, kind, track, encodings, audio } => self.media_pipe.set_sender(mid, kind, track, encodings, audio),
            TransportCmd::PlayTone { mid, tone } => self.media_pipe.play_tone(&mid, tone),
            TransportCmd::RemoveTransceiver { mid } => {
                self.transceivers.retain(|c| c.mid != mid);
                self.media_pipe.remove(&mid);
                self.end_streams(Some(&mid), now);
                if let Some(mux) = self.rtp_mux.as_mut() { mux.remove_transceiver(&mid); }
            }
            TransportCmd::EndStreams { mid } => self.end_streams(Some(&mid), now),
            TransportCmd::CreateDataChannel(meta) => self.dc_mgr.register_local(meta),
            TransportCmd::AssignStream { id, stream_id } => self.dc_mgr.assign_stream(id, stream_id),
            TransportCmd::SendDataChannel { id, payload } => self.dc_mgr.send(id, payload),
            TransportCmd::CloseDataChannel { id } => self.dc_mgr.close_channel(id, &mut self.events),
        }
    }

    fn handle_packet(&mut self, data: &[u8], from: SocketAddr, stream: Option<usize>, now: u64) {
        let Some((data, peer)) = self.paths.receive(data, from, stream, now, &mut self.events) else { return };
        if data[0] < 128 {
            self.start_dtls(now);
            let Some(dtls) = self.dtls.as_mut() else {
                self.early_dtls = Some(data.into_owned());
                return;
            };
            if dtls.receive(&data, now).is_ok() { self.paths.note_authentic(peer, data.len(), now); }
            while let Some(record) = self.dtls.as_mut().and_then(DtlsEndpoint::read) {
                let Some(sctp) = self.sctp.as_mut() else { continue };
                sctp.receive(&record, now);
                // SCTP holds one control answer at a time, so it leaves before the next packet.
                self.flush_sctp(now);
            }
        } else if let Some(mux) = self.rtp_mux.as_mut() {
            let before = mux.authentic_packets();
            let events = mux.receive_packet(&data, now as f64 / 1000.0);
            if mux.authentic_packets() != before { self.paths.note_authentic(peer, data.len(), now); }
            for ev in events { self.media_pipe.handle_mux_event(ev, now); }
            if self.media_pipe.has_arrivals() { self.next_stats_ms = 0; }
        }
    }

    /// DTLS begins when ICE has a path and both descriptions are in.
    fn start_dtls(&mut self, now: u64) {
        let (None, Some((fingerprints, client)), true) = (&self.dtls, &self.dtls_config, self.paths.is_nominated()) else { return };
        let endpoint = Some(fingerprints.clone()).filter(|f| !f.is_empty()).and_then(|fingerprints| if *client {
            DtlsClient::with_identity(fingerprints, &self.identity, true, now).map(DtlsEndpoint::Client).ok()
        } else {
            DtlsServer::with_remote_fingerprint(&self.identity, fingerprints, now).map(DtlsEndpoint::Server).ok()
        });
        let Some(mut endpoint) = endpoint else { return self.fail_dtls(DtlsFailure::Fingerprint) };
        self.set_dtls_state(DtlsTransportState::Connecting);
        if let Some(data) = self.early_dtls.take() {
            let _ = endpoint.receive(&data, now);
        }
        self.dtls = Some(endpoint);
    }

    fn close_dtls(&mut self, now: u64) {
        if let Some(dtls) = self.dtls.as_mut() {
            dtls.close();
            dtls.flush(&mut self.paths, now);
        }
    }

    /// The peer is another one from now on: what ran with the last one ends.
    fn drop_association(&mut self, now: u64) {
        self.close_dtls(now);
        (self.dtls, self.early_dtls, self.rtp_mux, self.sctp) = (None, None, None, None);
        self.dc_mgr.close_all(&mut self.events);
        self.events.push_back(TransportEvent::SctpState(SctpTransportState::Connecting, None));
        self.set_dtls_state(DtlsTransportState::New);
    }

    fn fail_dtls(&mut self, why: DtlsFailure) {
        self.set_dtls_state(DtlsTransportState::Failed);
        self.events.push_back(TransportEvent::DtlsFailed(why));
    }

    fn set_dtls_state(&mut self, state: DtlsTransportState) {
        if state != self.dtls_state {
            self.dtls_state = state;
            self.events.push_back(TransportEvent::DtlsState(state));
        }
    }

    fn update_ice_state(&mut self, now: u64) {
        if let Some(state) = self.ice_state.update(self.paths.state(), self.paths.peer(now).is_some(), now) {
            self.events.push_back(TransportEvent::IceConnection(state));
        }
    }

    fn tick(&mut self) {
        let (now, pair) = (self.now_ms(), self.paths.pair_changes);
        self.paths.tick(now, &mut self.events);
        if self.paths.pair_changes != pair {
            self.next_stats_ms = 0;
            self.events.push_back(TransportEvent::SelectedPair);
        }
        self.update_ice_state(now);
        self.drive_dtls(now);
        self.drive_data(now);
        // New senders and receivers are in the stats before their first packet reaches the peer.
        if now >= self.next_stats_ms {
            self.next_stats_ms = now + 50;
            self.publish_stats(now);
        }
        // A track is unmuted once the numbers say so too.
        self.media_pipe.announce_arrivals();
        self.drive_media(now);
        flush(&self.ev_tx, &mut self.events);
    }

    fn drive_dtls(&mut self, now: u64) {
        self.start_dtls(now);
        let Some(dtls) = self.dtls.as_mut() else { return };
        let _ = dtls.timeout(now);
        dtls.flush(&mut self.paths, now);
        match dtls.state() {
            DtlsEvent::Open if self.dtls_state == DtlsTransportState::Connecting => {
                let mux = dtls.srtp_keys().and_then(|keys| RtpMux::new(&keys, &self.cname).ok());
                let Some(mut mux) = mux else { return self.fail_dtls(DtlsFailure::Dtls { received_alert: None }) };
                for config in &self.transceivers { mux.upsert_transceiver(config.clone()); }
                self.rtp_mux = Some(mux);
                self.next_stats_ms = 0;
                self.set_dtls_state(DtlsTransportState::Connected);
            }
            DtlsEvent::Closed(why) if !matches!(self.dtls_state, DtlsTransportState::Closed | DtlsTransportState::Failed) => {
                match why {
                    DtlsClose::PeerClosed => self.set_dtls_state(DtlsTransportState::Closed),
                    DtlsClose::BadPin => self.fail_dtls(DtlsFailure::Fingerprint),
                    DtlsClose::PeerAlert(alert) => self.fail_dtls(DtlsFailure::Dtls { received_alert: Some(alert) }),
                    DtlsClose::Refused(_) | DtlsClose::Local => self.fail_dtls(DtlsFailure::Dtls { received_alert: None }),
                }
                self.rtp_mux = None;
                self.events.push_back(TransportEvent::SctpState(SctpTransportState::Closed, None));
                self.dc_mgr.close_all(&mut self.events);
            }
            _ => (),
        }
    }

    fn drive_data(&mut self, now: u64) {
        if let (None, Some(port), DtlsTransportState::Connected) = (&self.sctp, self.sctp_port, self.dtls_state) {
            let mut random = [0u8; 32];
            let _ = os_random(&mut random);
            self.sctp = Some(if self.dtls_config.as_ref().is_some_and(|(_, client)| *client) {
                let [a, b, c, d, e, f, g, h, ..] = random;
                Sctp::initiator_webrtc(SCTP_PORT, port, [a, b, c, d, e, f, g, h], now)
            } else {
                Sctp::responder_webrtc(SCTP_PORT, random, now)
            });
        }
        self.flush_sctp(now);
        let Some(sctp) = self.sctp.as_mut() else { return };
        // While script is behind, messages stay in SCTP and its window slows the peer down.
        while self.events.len() < EVENT_CHANNEL_CAP {
            let Some(event) = sctp.poll_rich() else { break };
            self.dc_mgr.handle_sctp_event(event, sctp, now, &mut self.events);
        }
        self.flush_sctp(now);
        if let Some(sctp) = self.sctp.as_mut() { self.dc_mgr.drive(sctp, now, &mut self.events); }
        self.flush_sctp(now);
        if let Some(sctp) = &self.sctp { self.dc_mgr.note_transmitted(sctp, &mut self.events); }
    }

    fn flush_sctp(&mut self, now: u64) {
        let (Some(sctp), Some(dtls)) = (self.sctp.as_mut(), self.dtls.as_mut()) else { return };
        while let Some(packet) = sctp.transmit(now) {
            if dtls.write(&packet).is_err() { break; }
            dtls.flush(&mut self.paths, now);
        }
    }

    /// Runs the encoders and RTCP over SRTP.
    fn drive_media(&mut self, now: u64) {
        self.media_pipe.step_receivers(now);
        if self.paths.peer(now).is_none() { return; }
        let Some(mux) = self.rtp_mux.as_mut() else { return };
        for packet in self.media_pipe.step_senders(now, mux) { self.paths.send(&packet, now); }
        if now.saturating_sub(self.last_periodic_ms) >= 50 {
            self.last_periodic_ms = now;
            for ev in mux.poll_periodic(now as f64 / 1000.0) { self.media_pipe.handle_mux_event(ev, now); }
        }
        while let Some(packet) = mux.poll_transmit() { self.paths.send(&packet, now); }
    }

    fn publish_stats(&mut self, now_ms: u64) {
        let mut stats = TransportStats {
            at_s: now_ms as f64 / 1000.0, wall_ms: wall_ms(), ice_role: Some(self.paths.role()),
            remote_certificate: self.dtls.as_ref().and_then(DtlsEndpoint::peer_certificate).map(<[u8]>::to_vec),
            bytes_sent: self.paths.bytes_sent, bytes_received: self.paths.bytes_received, traffic: self.paths.traffic,
            pairs: self.paths.pair_stats(now_ms), pair_changes: self.paths.pair_changes,
            local_candidates: self.paths.local_candidates(),
            rtp: self.rtp_mux.as_ref().map(RtpMux::stats_snapshot).unwrap_or_default(),
            channels: self.dc_mgr.stats_snapshot(), ..TransportStats::default()
        };
        self.media_pipe.publish(now_ms, &mut stats);
        self.stats.publish(stats);
    }

    /// Tells the peer and the relays. Script has already closed everything on its side.
    fn end_streams(&mut self, mid: Option<&str>, now: u64) {
        let Some(mux) = self.rtp_mux.as_mut() else { return };
        mux.say_goodbye(mid, now as f64 / 1000.0);
        while let Some(packet) = mux.poll_transmit() { self.paths.send(&packet, now); }
    }

    fn teardown(&mut self) {
        let now = self.now_ms();
        self.end_streams(None, now);
        self.close_dtls(now);
        self.paths.release_relays(now);
    }
}

/// What script is told of the ICE agent.
struct IceState {
    told: IceConnectionState,
    /// When the search counts as over: W3C `completed` is for when no pair is left to check.
    over_ms: Option<u64>,
}

impl IceState {
    /// The new state, if it changed. `path`: packets still reach the peer.
    fn update(&mut self, agent: IceAgentState, path: bool, now: u64) -> Option<IceConnectionState> {
        let was_connected = matches!(self.told, IceConnectionState::Connected | IceConnectionState::Completed);
        if agent != IceAgentState::Completed { self.over_ms = None; }
        let state = match agent {
            IceAgentState::New => return None,
            // A restart keeps the old path, and the state, until the new one is found.
            IceAgentState::Checking if was_connected && path => return None,
            IceAgentState::Checking => IceConnectionState::Checking,
            IceAgentState::Completed if now >= *self.over_ms.get_or_insert(now + ICE_SETTLE_MS) => IceConnectionState::Completed,
            IceAgentState::Connected | IceAgentState::Completed if was_connected => return None,
            IceAgentState::Connected | IceAgentState::Completed => IceConnectionState::Connected,
            IceAgentState::Disconnected => IceConnectionState::Disconnected,
            IceAgentState::Failed => IceConnectionState::Failed,
        };
        (std::mem::replace(&mut self.told, state) != state).then_some(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_channel_keeps_the_unsent_tail_in_order() {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut pending = VecDeque::from([1, 2, 3]);
        flush(&tx, &mut pending);
        pending.push_back(4);
        flush(&tx, &mut pending);
        assert_eq!(rx.try_recv().unwrap(), 1);
        assert_eq!(pending, [2, 3, 4]);
        flush(&tx, &mut pending);
        assert_eq!(rx.try_recv().unwrap(), 2);
        drop(rx);
        flush(&tx, &mut pending);
        assert!(pending.is_empty());
    }

    #[test]
    fn the_search_is_over_when_no_pair_can_be_asked_for_any_more() {
        use IceAgentState as Agent;
        use IceConnectionState::*;
        let mut ice = IceState { told: New, over_ms: None };
        let told: Vec<_> = [
            (Agent::New, 0), (Agent::Checking, 0), (Agent::Completed, 100), (Agent::Completed, 3_099), (Agent::Completed, 3_100), (Agent::Completed, 3_200),
            // Restarted.
            (Agent::Checking, 4_000), (Agent::Completed, 4_100), (Agent::Connected, 4_200), (Agent::Disconnected, 5_000), (Agent::Completed, 5_100), (Agent::Failed, 8_000),
        ].into_iter().filter_map(|(agent, now)| Some((now, ice.update(agent, true, now)?))).collect();
        assert_eq!(told, [(0, Checking), (100, Connected), (3_100, Completed), (5_000, Disconnected), (5_100, Connected), (8_000, Failed)]);
        assert_eq!(IceState { told: Connected, over_ms: None }.update(Agent::Checking, false, 0), Some(Checking), "the path is gone");
    }
}

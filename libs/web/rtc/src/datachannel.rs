//! `RTCDataChannel` state machine, RFC 8832 DCEP handshake, even/odd stream ID allocation,
//! ordered/unordered + PR-SCTP delivery, RFC 6525 stream reset, and atomic `bufferedAmount`
//! + `bufferedAmountLowThreshold` tracking.

use crate::peer_state::{
    DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState, RtcEvent,
};
use makepad_webrtc::sctp::{
    dcep::{
        self, ChannelType, DcepMessage, DcepOpen, PPID_BINARY, PPID_BINARY_EMPTY, PPID_STRING,
        PPID_STRING_EMPTY,
    },
    Sctp, SctpRichEvent, SendPolicy,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
};

pub const MAX_DATA_CHANNELS_PER_PC: usize = 64;
pub const MAX_DC_BUFFERED_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_DC_MESSAGE_BYTES: usize = 256 * 1024;

/// Lock-free counters shared between `RtcPeerConnection` and the background transport actor
/// so `bufferedAmount` reflects `send()` synchronously and drains accurately on SCTP SACKs.
pub struct DataChannelCounters {
    pub sent_total: AtomicU64,
    pub acked_total: AtomicU64,
    pub low_threshold: AtomicUsize,
}

impl DataChannelCounters {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            sent_total: AtomicU64::new(0),
            acked_total: AtomicU64::new(0),
            low_threshold: AtomicUsize::new(0),
        })
    }

    pub fn buffered_amount(&self) -> usize {
        let sent = self.sent_total.load(Ordering::Acquire);
        let acked = self.acked_total.load(Ordering::Acquire);
        sent.saturating_sub(acked) as usize
    }
}

#[derive(Clone)]
pub struct DataChannelMeta {
    pub id: DataChannelId,
    pub label: String,
    pub protocol: String,
    pub ordered: bool,
    pub max_packet_life_time: Option<u16>,
    pub max_retransmits: Option<u16>,
    pub negotiated: bool,
    pub stream_id: Option<u16>,
    pub state: DataChannelState,
    pub counters: Arc<DataChannelCounters>,
    pub messages_sent: u64,
    pub bytes_sent: u64,
    pub messages_received: u64,
    pub bytes_received: u64,
}

struct ActorChannel {
    meta: DataChannelMeta,
    dcep_sent: bool,
    submitted_bytes: u64,
    last_reported_buffered: usize,
    pending_out: Vec<DataChannelPayload>,
}

impl ActorChannel {
    fn send_policy(&self) -> SendPolicy {
        SendPolicy {
            unordered: !self.meta.ordered,
            max_retransmits: self.meta.max_retransmits,
            max_packet_life_time_ms: self.meta.max_packet_life_time.map(u32::from),
        }
    }
}

/// Owned by the transport actor; drives DCEP, stream ID allocation, send/recv, and resets.
pub struct DataChannelManager {
    channels: HashMap<DataChannelId, ActorChannel>,
    stream_to_id: HashMap<u16, DataChannelId>,
    dtls_is_client: Option<bool>,
    sctp_open: bool,
    next_even: u16,
    next_odd: u16,
    next_remote_dc_id: u64,
}

impl DataChannelManager {
    pub fn new(initial_remote_id: u64) -> Self {
        Self {
            channels: HashMap::new(),
            stream_to_id: HashMap::new(),
            dtls_is_client: None,
            sctp_open: false,
            next_even: 0,
            next_odd: 1,
            next_remote_dc_id: initial_remote_id,
        }
    }

    pub fn set_dtls_role(&mut self, is_client: bool) {
        self.dtls_is_client = Some(is_client);
        self.assign_pending_stream_ids();
    }

    /// Registers a locally created channel from `RtcPeerConnection::create_data_channel`.
    pub fn register_local(
        &mut self,
        id: DataChannelId,
        label: String,
        init: DataChannelInit,
        counters: Arc<DataChannelCounters>,
        sctp: Option<&mut Sctp>,
        now_ms: u64,
        events: &mut Vec<RtcEvent>,
    ) {
        if self.channels.len() >= MAX_DATA_CHANNELS_PER_PC {
            return;
        }
        let pre_stream = if init.negotiated { init.id } else { None };
        let meta = DataChannelMeta {
            id,
            label,
            protocol: init.protocol,
            ordered: init.ordered,
            max_packet_life_time: init.max_packet_life_time,
            max_retransmits: init.max_retransmits,
            negotiated: init.negotiated,
            stream_id: pre_stream,
            state: DataChannelState::Connecting,
            counters,
            messages_sent: 0,
            bytes_sent: 0,
            messages_received: 0,
            bytes_received: 0,
        };
        if let Some(s) = pre_stream {
            self.stream_to_id.insert(s, id);
        }
        self.channels.insert(
            id,
            ActorChannel {
                meta,
                dcep_sent: false,
                submitted_bytes: 0,
                last_reported_buffered: 0,
                pending_out: Vec::new(),
            },
        );
        self.assign_pending_stream_ids();
        if self.sctp_open {
            if let Some(sctp) = sctp {
                self.flush_dcep_opens(sctp, now_ms, events);
            }
        }
    }

    fn alloc_stream_id(&mut self) -> Option<u16> {
        let is_client = self.dtls_is_client?;
        let cursor = if is_client { &mut self.next_even } else { &mut self.next_odd };
        while *cursor < 1024 {
            let candidate = *cursor;
            *cursor = cursor.saturating_add(2);
            if !self.stream_to_id.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn assign_pending_stream_ids(&mut self) {
        if self.dtls_is_client.is_none() {
            return;
        }
        let ids: Vec<DataChannelId> = self
            .channels
            .iter()
            .filter(|(_, ch)| ch.meta.stream_id.is_none() && ch.meta.state == DataChannelState::Connecting)
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            if let Some(sid) = self.alloc_stream_id() {
                if let Some(ch) = self.channels.get_mut(&id) {
                    ch.meta.stream_id = Some(sid);
                    self.stream_to_id.insert(sid, id);
                }
            }
        }
    }

    pub fn on_sctp_open(&mut self, sctp: &mut Sctp, now_ms: u64, events: &mut Vec<RtcEvent>) {
        self.sctp_open = true;
        self.assign_pending_stream_ids();
        self.flush_dcep_opens(sctp, now_ms, events);
    }

    fn flush_dcep_opens(&mut self, sctp: &mut Sctp, now_ms: u64, events: &mut Vec<RtcEvent>) {
        let ids: Vec<DataChannelId> = self.channels.keys().copied().collect();
        for id in ids {
            let Some(ch) = self.channels.get_mut(&id) else { continue; };
            if ch.meta.state != DataChannelState::Connecting {
                continue;
            }
            let Some(stream_id) = ch.meta.stream_id else {
                continue;
            };
            if ch.meta.negotiated {
                ch.meta.state = DataChannelState::Open;
                events.push(RtcEvent::DataChannelState {
                    id,
                    state: DataChannelState::Open,
                });
                continue;
            }
            if !ch.dcep_sent {
                let (channel_type, reliability_param) = ChannelType::from_params(
                    ch.meta.ordered,
                    ch.meta.max_retransmits,
                    ch.meta.max_packet_life_time.map(u32::from),
                );
                let open = DcepOpen {
                    channel_type,
                    priority: 256,
                    reliability_param,
                    label: ch.meta.label.clone(),
                    protocol: ch.meta.protocol.clone(),
                };
                if let Some(wire) = dcep::encode_open(&open) {
                    if sctp.send_dcep(stream_id, &wire, now_ms).is_ok() {
                        ch.dcep_sent = true;
                    }
                }
            }
        }
    }

    /// Queues a user message on SCTP (buffering locally if SCTP send window is temporarily full).
    pub fn send(
        &mut self,
        id: DataChannelId,
        payload: DataChannelPayload,
        sctp: Option<&mut Sctp>,
        now_ms: u64,
    ) {
        let Some(ch) = self.channels.get_mut(&id) else { return; };
        if ch.meta.state != DataChannelState::Open {
            return;
        }
        ch.last_reported_buffered = ch.meta.counters.buffered_amount();
        ch.pending_out.push(payload);
        if let Some(sctp) = sctp {
            self.drain_pending_sends_for(id, sctp, now_ms);
        }
    }

    fn drain_pending_sends_for(&mut self, id: DataChannelId, sctp: &mut Sctp, now_ms: u64) {
        let Some(ch) = self.channels.get_mut(&id) else { return; };
        let Some(stream_id) = ch.meta.stream_id else { return; };
        let policy = ch.send_policy();
        while !ch.pending_out.is_empty() {
            let next = &ch.pending_out[0];
            let (ppid, bytes): (u32, &[u8]) = match next {
                DataChannelPayload::Text(s) => {
                    if s.is_empty() { (PPID_STRING_EMPTY, b"") } else { (PPID_STRING, s.as_bytes()) }
                }
                DataChannelPayload::Binary(b) => {
                    if b.is_empty() { (PPID_BINARY_EMPTY, b"") } else { (PPID_BINARY, b.as_slice()) }
                }
            };
            match sctp.send_with_policy(stream_id, ppid, bytes, policy, now_ms) {
                Ok(()) => {
                    let msg_len = bytes.len();
                    ch.meta.messages_sent = ch.meta.messages_sent.saturating_add(1);
                    ch.meta.bytes_sent = ch.meta.bytes_sent.saturating_add(msg_len as u64);
                    // Track exact wire-charged length matching sctp::assoc::Sender (empty uses 1 byte).
                    ch.submitted_bytes = ch.submitted_bytes.saturating_add(msg_len as u64);
                    ch.pending_out.remove(0);
                }
                Err(_) => break,
            }
        }
    }

    pub fn drain_all_pending_sends(&mut self, sctp: &mut Sctp, now_ms: u64) {
        let ids: Vec<DataChannelId> = self
            .channels
            .iter()
            .filter(|(_, c)| !c.pending_out.is_empty() && c.meta.state == DataChannelState::Open)
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            self.drain_pending_sends_for(id, sctp, now_ms);
        }
    }

    /// Processes an incoming `SctpRichEvent` from SCTP.
    pub fn handle_sctp_event(
        &mut self,
        event: SctpRichEvent,
        sctp: &mut Sctp,
        now_ms: u64,
        events: &mut Vec<RtcEvent>,
    ) {
        match event {
            SctpRichEvent::Open => self.on_sctp_open(sctp, now_ms, events),
            SctpRichEvent::Dcep { stream, bytes } => {
                sctp.release(bytes.len());
                let Some(msg) = dcep::decode(&bytes) else { return; };
                match msg {
                    DcepMessage::Open(open) => {
                        if self.channels.len() >= MAX_DATA_CHANNELS_PER_PC
                            || self.stream_to_id.contains_key(&stream)
                        {
                            return;
                        }
                        let _ = sctp.send_dcep(stream, &dcep::encode_ack(), now_ms);
                        let id = DataChannelId(self.next_remote_dc_id);
                        self.next_remote_dc_id = self.next_remote_dc_id.saturating_add(1);
                        let ordered = !open.channel_type.is_unordered();
                        let (max_retransmits, max_packet_life_time) = match open.channel_type {
                            ChannelType::PartialRexmitOrdered | ChannelType::PartialRexmitUnordered => {
                                (Some(open.reliability_param.min(u32::from(u16::MAX)) as u16), None)
                            }
                            ChannelType::PartialTimedOrdered | ChannelType::PartialTimedUnordered => {
                                (None, Some(open.reliability_param.min(u32::from(u16::MAX)) as u16))
                            }
                            _ => (None, None),
                        };
                        let meta = DataChannelMeta {
                            id,
                            label: open.label.clone(),
                            protocol: open.protocol.clone(),
                            ordered,
                            max_packet_life_time,
                            max_retransmits,
                            negotiated: false,
                            stream_id: Some(stream),
                            state: DataChannelState::Open,
                            counters: DataChannelCounters::new(),
                            messages_sent: 0,
                            bytes_sent: 0,
                            messages_received: 0,
                            bytes_received: 0,
                        };
                        self.stream_to_id.insert(stream, id);
                        self.channels.insert(
                            id,
                            ActorChannel {
                                meta,
                                dcep_sent: true,
                                submitted_bytes: 0,
                                last_reported_buffered: 0,
                                pending_out: Vec::new(),
                            },
                        );
                        events.push(RtcEvent::DataChannelOpened {
                            id,
                            label: open.label,
                            protocol: open.protocol,
                            stream_id: stream,
                        });
                        events.push(RtcEvent::DataChannelState {
                            id,
                            state: DataChannelState::Open,
                        });
                    }
                    DcepMessage::Ack => {
                        if let Some(&id) = self.stream_to_id.get(&stream) {
                            if let Some(ch) = self.channels.get_mut(&id) {
                                if ch.meta.state == DataChannelState::Connecting {
                                    ch.meta.state = DataChannelState::Open;
                                    events.push(RtcEvent::DataChannelState {
                                        id,
                                        state: DataChannelState::Open,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            SctpRichEvent::Message { stream, binary, bytes } => {
                sctp.release(bytes.len());
                let Some(&id) = self.stream_to_id.get(&stream) else { return; };
                let Some(ch) = self.channels.get_mut(&id) else { return; };
                // Per RFC 8832 §6, receiving user data before ACK implicitly opens a DCEP channel.
                if ch.meta.state == DataChannelState::Connecting && ch.dcep_sent {
                    ch.meta.state = DataChannelState::Open;
                    events.push(RtcEvent::DataChannelState {
                        id,
                        state: DataChannelState::Open,
                    });
                }
                ch.meta.messages_received = ch.meta.messages_received.saturating_add(1);
                ch.meta.bytes_received = ch.meta.bytes_received.saturating_add(bytes.len() as u64);
                let payload = if binary {
                    DataChannelPayload::Binary(bytes)
                } else {
                    match String::from_utf8(bytes) {
                        Ok(text) => DataChannelPayload::Text(text),
                        Err(err) => DataChannelPayload::Text(
                            String::from_utf8_lossy(err.as_bytes()).into_owned(),
                        ),
                    }
                };
                events.push(RtcEvent::DataChannelMessage { id, payload });
            }
            SctpRichEvent::StreamReset { stream } => {
                if let Some(&id) = self.stream_to_id.get(&stream) {
                    if let Some(ch) = self.channels.get_mut(&id) {
                        if ch.meta.state != DataChannelState::Closed {
                            ch.meta.state = DataChannelState::Closed;
                            events.push(RtcEvent::DataChannelState {
                                id,
                                state: DataChannelState::Closed,
                            });
                        }
                    }
                }
            }
            SctpRichEvent::Closed(_) => {
                self.close_all(events);
            }
        }
    }

    /// Synchronizes atomic `bufferedAmount` counters against SCTP SACKs and emits
    /// `DataChannelBufferedAmountLow` whenever a channel drains across its threshold.
    pub fn sync_buffered_amounts(&mut self, sctp: &Sctp, events: &mut Vec<RtcEvent>) {
        for (&id, ch) in &mut self.channels {
            let Some(stream) = ch.meta.stream_id else { continue; };
            let in_sctp = sctp.buffered_amount(stream) as u64;
            let now_acked = ch.submitted_bytes.saturating_sub(in_sctp);
            ch.meta.counters.acked_total.store(now_acked, Ordering::Release);
            let now_buffered = ch.meta.counters.buffered_amount();
            let threshold = ch.meta.counters.low_threshold.load(Ordering::Acquire);
            if ch.last_reported_buffered > threshold && now_buffered <= threshold {
                events.push(RtcEvent::DataChannelBufferedAmountLow { id });
            }
            ch.last_reported_buffered = now_buffered;
        }
    }

    /// Closes one channel via RFC 6525 `RE-CONFIG` stream reset.
    pub fn close_channel(
        &mut self,
        id: DataChannelId,
        sctp: Option<&mut Sctp>,
        events: &mut Vec<RtcEvent>,
    ) {
        let Some(ch) = self.channels.get_mut(&id) else { return; };
        if ch.meta.state == DataChannelState::Closed {
            return;
        }
        ch.pending_out.clear();
        if let (Some(stream), Some(sctp)) = (ch.meta.stream_id, sctp) {
            sctp.reset_stream(stream);
        }
        ch.meta.state = DataChannelState::Closed;
        events.push(RtcEvent::DataChannelState {
            id,
            state: DataChannelState::Closed,
        });
    }

    pub fn close_all(&mut self, events: &mut Vec<RtcEvent>) {
        self.sctp_open = false;
        for (&id, ch) in &mut self.channels {
            ch.pending_out.clear();
            if ch.meta.state != DataChannelState::Closed {
                ch.meta.state = DataChannelState::Closed;
                events.push(RtcEvent::DataChannelState {
                    id,
                    state: DataChannelState::Closed,
                });
            }
        }
    }

    pub fn stats_snapshot(&self) -> Vec<DataChannelMeta> {
        self.channels.values().map(|c| c.meta.clone()).collect()
    }
}

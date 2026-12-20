//! `RTCDataChannel`s on the transport thread: the RFC 8832 open handshake, ordered, unordered and
//! partially reliable delivery, and the RFC 8831 section 6.7 closing procedure.

use crate::peer_state::{
    DataChannelId, DataChannelInit, DataChannelPayload, DataChannelState, RtcEvent, SctpTransportState,
};
use crate::transport::TransportEvent;
use makepad_webrtc::sctp::{
    dcep::{
        self, ChannelType, DcepMessage, DcepOpen, PPID_BINARY, PPID_BINARY_EMPTY, PPID_STRING,
        PPID_STRING_EMPTY,
    },
    Sctp, SctpRichEvent, SendPolicy,
};
use std::collections::{BTreeMap, HashMap, VecDeque};

pub const MAX_DATA_CHANNELS_PER_PC: usize = 64;
pub const MAX_DC_BUFFERED_BYTES: usize = 16 * 1024 * 1024;
/// The largest message the SCTP layer sends or takes, so the `a=max-message-size` offered to peers.
pub const MAX_DC_MESSAGE_BYTES: usize = makepad_webrtc::sctp::MAX_MESSAGE;
/// Ids of channels the peer opens start here, clear of those `RtcPeerConnection` hands out.
const FIRST_REMOTE_ID: u64 = 1 << 48;
/// A stream reset is repeated this often, and this many times, until the peer resets its direction.
const RESET_RETRY_MS: u64 = 1_000;
const RESET_TRIES: u8 = 5;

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
    pub(crate) was_open: bool,
    /// Bytes given to `send()` and bytes that have been on the wire, as script knows them: the
    /// second moves only between its tasks, and not once the connection is closed.
    pub queued_bytes: u64,
    pub(crate) pending_messages: usize,
    pub transmitted_bytes: u64,
    pub buffered_amount_low_threshold: usize,
    pub messages_sent: u64,
    pub bytes_sent: u64,
    pub messages_received: u64,
    pub bytes_received: u64,
}

impl DataChannelMeta {
    pub(crate) fn new(id: DataChannelId, label: String, init: DataChannelInit, stream_id: Option<u16>) -> Self {
        Self {
            id, label, protocol: init.protocol, ordered: init.ordered,
            max_packet_life_time: init.max_packet_life_time, max_retransmits: init.max_retransmits,
            negotiated: init.negotiated, stream_id, state: DataChannelState::Connecting, was_open: false,
            queued_bytes: 0, pending_messages: 0, transmitted_bytes: 0, buffered_amount_low_threshold: 0,
            messages_sent: 0, bytes_sent: 0, messages_received: 0, bytes_received: 0,
        }
    }

    /// W3C `bufferedAmount`.
    pub fn buffered_amount(&self) -> usize { (self.queued_bytes - self.transmitted_bytes) as usize }

    /// Takes news from the wire. Returns whether `bufferedamountlow` is due.
    pub(crate) fn note_transmitted(&mut self, total: u64) -> bool {
        let (before, low) = (self.buffered_amount(), self.buffered_amount_low_threshold);
        self.transmitted_bytes = total.min(self.queued_bytes);
        before > low && self.buffered_amount() <= low && self.state == DataChannelState::Open
    }
}

struct ActorChannel {
    meta: DataChannelMeta,
    dcep_sent: bool,
    submitted_bytes: u64,
    transmitted_bytes: u64,
    pending_out: VecDeque<DataChannelPayload>,
    /// Closing: how often our direction of the stream was reset, and when last.
    resets: u8,
    reset_at: u64,
    peer_reset: bool,
}

impl ActorChannel {
    fn new(meta: DataChannelMeta) -> Self {
        Self {
            meta, dcep_sent: false, submitted_bytes: 0, transmitted_bytes: 0,
            pending_out: VecDeque::new(), resets: 0, reset_at: 0, peer_reset: false,
        }
    }

    fn send_policy(&self) -> SendPolicy {
        SendPolicy {
            unordered: !self.meta.ordered,
            max_retransmits: self.meta.max_retransmits,
            max_packet_life_time_ms: self.meta.max_packet_life_time.map(u32::from),
        }
    }

    fn set_state(&mut self, state: DataChannelState, events: &mut VecDeque<TransportEvent>) {
        if self.meta.state != state {
            self.meta.state = state;
            events.push_back(TransportEvent::Rtc(RtcEvent::DataChannelState { id: self.meta.id, state }));
        }
    }
}

/// Owned by the transport thread. `RtcPeerConnection` picks the stream ids.
pub(crate) struct DataChannelManager {
    max_channels: usize,
    /// In creation order, which is the order their opens go out.
    channels: BTreeMap<DataChannelId, ActorChannel>,
    stream_to_id: HashMap<u16, DataChannelId>,
    sctp_open: bool,
    remote_opened: u64,
}

impl Default for DataChannelManager {
    fn default() -> Self { Self::new(MAX_DATA_CHANNELS_PER_PC) }
}

impl DataChannelManager {
    pub fn new(max_channels: usize) -> Self {
        Self { max_channels, channels: BTreeMap::new(), stream_to_id: HashMap::new(), sctp_open: false, remote_opened: 0 }
    }

    pub fn register_local(&mut self, meta: DataChannelMeta) {
        if let Some(s) = meta.stream_id { self.stream_to_id.insert(s, meta.id); }
        self.channels.insert(meta.id, ActorChannel::new(meta));
    }

    pub fn assign_stream(&mut self, id: DataChannelId, stream_id: u16) {
        if let Some(ch) = self.channels.get_mut(&id) {
            ch.meta.stream_id = Some(stream_id);
            self.stream_to_id.insert(stream_id, id);
        }
    }

    /// Opens what waits for SCTP: negotiated channels at once, others by asking the peer.
    fn open_channels(&mut self, sctp: &mut Sctp, now_ms: u64, events: &mut VecDeque<TransportEvent>) {
        if !self.sctp_open { return; }
        let mut refused = Vec::new();
        for ch in self.channels.values_mut() {
            let (DataChannelState::Connecting, Some(stream), false) = (ch.meta.state, ch.meta.stream_id, ch.dcep_sent) else { continue };
            if ch.meta.negotiated {
                ch.set_state(DataChannelState::Open, events);
                continue;
            }
            let (channel_type, reliability_param) = ChannelType::from_params(
                ch.meta.ordered, ch.meta.max_retransmits, ch.meta.max_packet_life_time.map(u32::from));
            let open = DcepOpen {
                channel_type, priority: 256, reliability_param,
                label: ch.meta.label.clone(), protocol: ch.meta.protocol.clone(),
            };
            match dcep::encode_open(&open) {
                // A full send buffer is tried again on the next tick.
                Some(wire) => ch.dcep_sent = sctp.send_dcep(stream, &wire, now_ms).is_ok(),
                None => refused.push(ch.meta.id),
            }
        }
        for id in refused { self.finish(id, events); }
    }

    pub fn send(&mut self, id: DataChannelId, payload: DataChannelPayload) {
        let Some(ch) = self.channels.get_mut(&id) else { return; };
        if ch.meta.state != DataChannelState::Open { return; }
        ch.pending_out.push_back(payload);
    }

    fn submit(ch: &mut ActorChannel, sctp: &mut Sctp, now_ms: u64) {
        let Some(stream_id) = ch.meta.stream_id else { return; };
        let policy = ch.send_policy();
        while let Some(next) = ch.pending_out.front() {
            let (ppid, bytes): (u32, &[u8]) = match next {
                DataChannelPayload::Text(s) if s.is_empty() => (PPID_STRING_EMPTY, b""),
                DataChannelPayload::Text(s) => (PPID_STRING, s.as_bytes()),
                DataChannelPayload::Binary(b) if b.is_empty() => (PPID_BINARY_EMPTY, b""),
                DataChannelPayload::Binary(b) => (PPID_BINARY, b),
            };
            if sctp.send_with_policy(stream_id, ppid, bytes, policy, now_ms).is_err() { break; }
            let len = bytes.len() as u64;
            ch.meta.messages_sent += 1;
            ch.meta.bytes_sent += len;
            ch.submitted_bytes += len;
            ch.pending_out.pop_front();
        }
    }

    /// Reports what went on the wire since the last tick.
    pub fn note_transmitted(&mut self, sctp: &Sctp, events: &mut VecDeque<TransportEvent>) {
        for ch in self.channels.values_mut() {
            let Some(stream) = ch.meta.stream_id else { continue };
            // An empty message weighs a byte in SCTP and none here, hence the comparison.
            let total = ch.submitted_bytes.saturating_sub(sctp.unsent_amount(stream) as u64);
            if total <= ch.transmitted_bytes { continue; }
            ch.transmitted_bytes = total;
            events.push_back(TransportEvent::Transmitted(ch.meta.id, total));
        }
    }

    /// One tick: opens, sends and closing.
    pub fn drive(&mut self, sctp: &mut Sctp, now_ms: u64, events: &mut VecDeque<TransportEvent>) {
        self.open_channels(sctp, now_ms, events);
        let mut finished = Vec::new();
        for ch in self.channels.values_mut() {
            let pending = ch.pending_out.len();
            Self::submit(ch, sctp, now_ms);
            if ch.pending_out.len() != pending {
                events.push_back(TransportEvent::Submitted(ch.meta.id, pending - ch.pending_out.len()));
            }
            let Some(stream) = ch.meta.stream_id else { continue };
            if ch.meta.state != DataChannelState::Closing { continue; }
            if ch.resets != 0 && ch.peer_reset || !ch.dcep_sent && !ch.meta.negotiated {
                finished.push(ch.meta.id);
                continue;
            }
            let due = if ch.resets == 0 { ch.pending_out.is_empty() && sctp.buffered_amount(stream) == 0 } else { now_ms >= ch.reset_at + RESET_RETRY_MS };
            if !due { continue; }
            if ch.resets >= RESET_TRIES {
                finished.push(ch.meta.id);
            } else if sctp.next_timeout() != Some(0) && sctp.reset_stream(stream) {
                // The association holds one control packet: the next reset waits until this one left.
                ch.resets += 1;
                ch.reset_at = now_ms;
            }
        }
        for id in finished { self.finish(id, events); }
    }

    /// The channel is gone and its stream is free again.
    fn finish(&mut self, id: DataChannelId, events: &mut VecDeque<TransportEvent>) {
        let Some(mut ch) = self.channels.remove(&id) else { return };
        if let Some(s) = ch.meta.stream_id { self.stream_to_id.remove(&s); }
        ch.set_state(DataChannelState::Closed, events);
    }

    pub fn handle_sctp_event(
        &mut self,
        event: SctpRichEvent,
        sctp: &mut Sctp,
        now_ms: u64,
        events: &mut VecDeque<TransportEvent>,
    ) {
        match event {
            SctpRichEvent::Open => {
                self.sctp_open = true;
                events.push_back(TransportEvent::SctpState(SctpTransportState::Connected, sctp.streams()));
            }
            SctpRichEvent::Dcep { stream, bytes } => {
                sctp.release(bytes.len());
                match dcep::decode(&bytes) {
                    Some(DcepMessage::Open(open)) => self.on_remote_open(stream, open, sctp, now_ms, events),
                    Some(DcepMessage::Ack) => {
                        if let Some(ch) = self.by_stream(stream).filter(|c| c.meta.state == DataChannelState::Connecting) {
                            ch.set_state(DataChannelState::Open, events);
                        }
                    }
                    None => (),
                }
            }
            SctpRichEvent::Message { stream, binary, bytes } => {
                sctp.release(bytes.len().max(1));
                let Some(ch) = self.by_stream(stream) else { return; };
                // RFC 8832 section 6: data ahead of the acknowledgement opens the channel too.
                if ch.meta.state == DataChannelState::Connecting && ch.dcep_sent {
                    ch.set_state(DataChannelState::Open, events);
                }
                ch.meta.messages_received += 1;
                ch.meta.bytes_received += bytes.len() as u64;
                if ch.meta.state != DataChannelState::Open { return; }
                let payload = if binary {
                    DataChannelPayload::Binary(bytes)
                } else {
                    DataChannelPayload::Text(String::from_utf8(bytes)
                        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
                };
                events.push_back(TransportEvent::Rtc(RtcEvent::DataChannelMessage { id: ch.meta.id, payload }));
            }
            // The peer closed: `drive` resets our direction in return.
            SctpRichEvent::StreamReset { stream } => {
                if let Some(ch) = self.by_stream(stream) {
                    ch.peer_reset = true;
                    ch.pending_out.clear();
                    ch.set_state(DataChannelState::Closing, events);
                }
            }
            SctpRichEvent::Closed(_) => {
                events.push_back(TransportEvent::SctpState(SctpTransportState::Closed, None));
                self.close_all(events);
            }
        }
    }

    fn by_stream(&mut self, stream: u16) -> Option<&mut ActorChannel> {
        self.channels.get_mut(self.stream_to_id.get(&stream)?)
    }

    fn on_remote_open(&mut self, stream: u16, open: DcepOpen, sctp: &mut Sctp, now_ms: u64, events: &mut VecDeque<TransportEvent>) {
        if self.stream_to_id.contains_key(&stream) { return; }
        if self.channels.len() >= self.max_channels {
            eprintln!("RTC: refusing a data channel, {} are open", self.max_channels);
            sctp.reset_stream(stream);
            return;
        }
        let _ = sctp.send_dcep(stream, &dcep::encode_ack(), now_ms);
        let param = open.reliability_param.min(u32::from(u16::MAX)) as u16;
        let (max_retransmits, max_packet_life_time) = match open.channel_type {
            ChannelType::PartialRexmitOrdered | ChannelType::PartialRexmitUnordered => (Some(param), None),
            ChannelType::PartialTimedOrdered | ChannelType::PartialTimedUnordered => (None, Some(param)),
            ChannelType::ReliableOrdered | ChannelType::ReliableUnordered => (None, None),
        };
        let id = DataChannelId(FIRST_REMOTE_ID + self.remote_opened);
        self.remote_opened += 1;
        let init = DataChannelInit {
            ordered: !open.channel_type.is_unordered(), max_packet_life_time, max_retransmits,
            protocol: open.protocol, negotiated: false, id: None,
        };
        let mut meta = DataChannelMeta::new(id, open.label, init, Some(stream));
        meta.state = DataChannelState::Open;
        self.stream_to_id.insert(stream, id);
        events.push_back(TransportEvent::RemoteChannel(meta.clone()));
        self.channels.insert(id, ActorChannel { dcep_sent: true, ..ActorChannel::new(meta) });
    }

    /// Starts the closing procedure. Messages already sent go out first.
    pub fn close_channel(&mut self, id: DataChannelId, events: &mut VecDeque<TransportEvent>) {
        let Some(ch) = self.channels.get_mut(&id) else { return; };
        if ch.meta.state == DataChannelState::Connecting && !ch.dcep_sent {
            self.finish(id, events);
        } else {
            // `close()` already told script.
            ch.meta.state = DataChannelState::Closing;
        }
    }

    /// The association is gone, and every channel with it.
    pub fn close_all(&mut self, events: &mut VecDeque<TransportEvent>) {
        self.sctp_open = false;
        for id in self.channels.keys().copied().collect::<Vec<_>>() { self.finish(id, events); }
    }

    pub fn stats_snapshot(&self) -> Vec<DataChannelMeta> {
        self.channels.values().map(|c| c.meta.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DataChannelState::*;

    /// Two managers over SCTP on a link that can lose packets.
    struct Link { sctp: [Sctp; 2], dc: [DataChannelManager; 2], events: [VecDeque<TransportEvent>; 2], now: u64 }

    impl Link {
        fn open() -> Self {
            let mut link = Self {
                sctp: [Sctp::initiator_webrtc(5000, 5000, [1, 2, 3, 4, 5, 6, 7, 8], 0), Sctp::responder_webrtc(5000, [2; 32], 0)],
                dc: Default::default(), events: Default::default(), now: 0,
            };
            link.run(100, |_, _| true);
            assert!(link.dc.iter().all(|d| d.sctp_open));
            link
        }

        /// Runs `ms` milliseconds. `passes(side, packet)` says whether a packet that `side` sent arrives.
        fn run(&mut self, ms: u64, mut passes: impl FnMut(usize, &[u8]) -> bool) {
            for now in self.now..self.now + ms {
                for side in [0, 1] {
                    while let Some(ev) = self.sctp[side].poll_rich() {
                        self.dc[side].handle_sctp_event(ev, &mut self.sctp[side], now, &mut self.events[side]);
                    }
                    self.dc[side].drive(&mut self.sctp[side], now, &mut self.events[side]);
                    while let Some(packet) = self.sctp[side].transmit(now) {
                        if passes(side, &packet) { self.sctp[1 - side].receive(&packet, now); }
                    }
                    self.dc[side].note_transmitted(&self.sctp[side], &mut self.events[side]);
                }
            }
            self.now += ms;
        }

        fn create(&mut self, side: usize, id: u64, stream: u16, init: DataChannelInit) {
            self.dc[side].register_local(DataChannelMeta::new(DataChannelId(id), format!("c{id}"), init, Some(stream)));
        }

        fn states(&self, side: usize, id: DataChannelId) -> Vec<DataChannelState> {
            self.events[side].iter().filter_map(|e| match e {
                TransportEvent::Rtc(RtcEvent::DataChannelState { id: i, state }) if *i == id => Some(*state),
                TransportEvent::RemoteChannel(meta) if meta.id == id => Some(meta.state),
                _ => None,
            }).collect()
        }
    }

    const A: DataChannelId = DataChannelId(1);
    const B: DataChannelId = DataChannelId(2);
    const REMOTE: DataChannelId = DataChannelId(FIRST_REMOTE_ID);
    /// RFC 6525 RE-CONFIG is chunk type 130, after the 12-byte common header.
    fn is_reset(packet: &[u8]) -> bool { packet[12] == 130 }

    #[test]
    fn maximum_message_survives_fragment_loss() {
        let mut link = Link::open();
        link.create(0, 1, 0, DataChannelInit::default());
        link.run(100, |_, _| true);
        let bytes: Vec<_> = (0..262_144).map(|i| (i * 31 + 7) as u8).collect();
        let payload = DataChannelPayload::Binary(bytes);
        link.dc[0].send(A, payload.clone());
        let mut data = 0;
        link.run(3_000, |side, p| {
            if side != 0 || p[12] != 0 { return true; }
            data += 1;
            data != 3
        });
        assert!(data > 3);
        let messages: Vec<_> = link.events[1].iter().filter_map(|ev| match ev {
            TransportEvent::Rtc(RtcEvent::DataChannelMessage { id: REMOTE, payload }) => Some(payload),
            _ => None,
        }).collect();
        assert_eq!(messages, [&payload]);
        assert_eq!(link.sctp[0].buffered_amount(0), 0);
    }

    #[test]
    fn a_lost_stream_reset_is_sent_again() {
        let mut link = Link::open();
        link.create(0, 1, 0, DataChannelInit::default());
        link.run(100, |_, _| true);
        link.dc[0].close_channel(A, &mut VecDeque::new());
        let mut lost = 0;
        link.run(500, |_, p| { let lose = is_reset(p); lost += u32::from(lose); !lose });
        assert_eq!((lost, link.states(0, A), link.states(1, REMOTE)), (1, vec![Open], vec![Open]));
        link.run(1_500, |_, _| true);
        assert_eq!((link.states(0, A), link.states(1, REMOTE)), (vec![Open, Closed], vec![Open, Closing, Closed]));
        assert!(link.dc.iter().all(|d| d.channels.is_empty() && d.stream_to_id.is_empty()));
    }

    #[test]
    fn a_peer_that_never_answers_a_reset_does_not_hold_the_channel_open() {
        let mut link = Link::open();
        link.create(0, 1, 0, DataChannelInit::default());
        link.run(100, |_, _| true);
        link.dc[0].close_channel(A, &mut VecDeque::new());
        link.run(4_000, |_, p| !is_reset(p));
        assert_eq!(link.states(0, A), [Open]);
        link.run(2_000, |_, p| !is_reset(p));
        assert_eq!(link.states(0, A), [Open, Closed]);
    }

    #[test]
    fn channels_closed_together_all_reset_their_streams() {
        let mut link = Link::open();
        for i in 0..8 { link.create(0, 10 + i, 2 * i as u16, DataChannelInit::default()); }
        link.run(100, |_, _| true);
        for i in 0..8 {
            let id = DataChannelId(if i % 2 == 0 { 10 + i } else { FIRST_REMOTE_ID + i });
            link.dc[(i % 2) as usize].close_channel(id, &mut VecDeque::new());
        }
        link.run(500, |_, _| true);
        assert!(link.dc.iter().all(|d| d.channels.is_empty()), "left: {} and {}", link.dc[0].channels.len(), link.dc[1].channels.len());
    }

    #[test]
    fn a_negotiated_channel_opens_without_asking_and_closes_with_its_peer() {
        let mut link = Link::open();
        let init = || DataChannelInit { negotiated: true, id: Some(7), ..Default::default() };
        link.create(0, 1, 7, init());
        link.create(1, 2, 7, init());
        link.run(20, |_, p| { assert!(p.windows(2).all(|w| w != [dcep::MSG_OPEN, 0x80]), "no open message"); true });
        assert_eq!((link.states(0, A), link.states(1, B)), (vec![Open], vec![Open]));
        link.dc[1].close_channel(B, &mut VecDeque::new());
        link.run(100, |_, _| true);
        assert_eq!((link.states(0, A), link.states(1, B)), (vec![Open, Closing, Closed], vec![Open, Closed]));
    }

    #[test]
    fn a_channel_closed_before_it_opened_never_bothers_the_peer() {
        let mut link = Link::open();
        link.create(0, 1, 0, DataChannelInit::default());
        let mut events = VecDeque::new();
        link.dc[0].close_channel(A, &mut events);
        assert!(matches!(events.make_contiguous(), [TransportEvent::Rtc(RtcEvent::DataChannelState { id: A, state: Closed })]));
        link.run(100, |_, _| true);
        assert!(matches!(link.events[1].make_contiguous(), [TransportEvent::SctpState(SctpTransportState::Connected, Some(1024))]));
    }

    /// `bufferedAmount` counts what has not been on the wire, so a lost packet does not hold it up.
    #[test]
    fn transmitted_bytes_are_told_before_the_peer_acknowledges_them() {
        let mut link = Link::open();
        link.create(0, 1, 0, DataChannelInit::default());
        link.run(100, |_, _| true);
        let told = |link: &Link| link.events[0].iter().filter_map(|e| match e {
            TransportEvent::Transmitted(A, total) => Some(*total),
            _ => None,
        }).collect::<Vec<_>>();
        for n in [0, 1_000, 60_000] { link.dc[0].send(A, DataChannelPayload::Binary(vec![0; n])); }
        link.run(2, |_, _| false);
        let first = told(&link);
        assert!(matches!(first[..], [total] if (1_000..61_000).contains(&total)), "one congestion window went out: {first:?}");
        link.run(3_000, |_, _| true);
        let all = told(&link);
        assert!(all.is_sorted() && all.last() == Some(&61_000), "{all:?}");
    }

    #[test]
    fn buffered_amount_low_is_due_on_the_way_down_only() {
        let mut meta = DataChannelMeta::new(A, "a".into(), DataChannelInit::default(), Some(0));
        meta.state = Open;
        meta.buffered_amount_low_threshold = 10;
        assert!(!meta.note_transmitted(0), "it never was above the threshold");
        meta.queued_bytes = 100;
        assert!(!meta.note_transmitted(80));
        assert_eq!(meta.buffered_amount(), 20);
        assert!(meta.note_transmitted(90) && !meta.note_transmitted(95), "once");
        meta.queued_bytes = 200;
        meta.state = Closing;
        assert!(!meta.note_transmitted(200));
        assert_eq!(meta.buffered_amount(), 0);
    }
}

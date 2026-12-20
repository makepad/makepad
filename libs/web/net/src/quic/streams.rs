use super::{
    invalid,
    params::TransportParams,
    wire::{Frame, MAX_VARINT},
    Result,
};
use std::collections::{BTreeMap, VecDeque};

/// Disjoint unread fragments. Offsets below read have already been delivered.
#[derive(Default)]
pub(super) struct Reassembly {
    pub read: u64,
    parts: BTreeMap<u64, Vec<u8>>,
}
impl Reassembly {
    pub fn insert(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|n| *n <= MAX_VARINT)
            .ok_or_else(|| invalid("offset overflow"))?;
        let mut pos = self.read.max(offset);
        if let Some((&start, part)) = self.parts.range(..=pos).next_back() {
            pos = pos.max(start + part.len() as u64);
        }
        let mut gaps = Vec::new();
        if pos < end {
            for (&start, part) in self.parts.range(pos..end) {
                if start > pos {
                    gaps.push((pos, start));
                }
                pos = pos.max(start + part.len() as u64);
            }
            if pos < end {
                gaps.push((pos, end));
            }
        }
        for (lo, hi) in gaps {
            self.parts.insert(lo, bytes[(lo - offset) as usize..(hi - offset) as usize].to_vec());
        }
        Ok(())
    }
    pub fn drain(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(p) = self.parts.remove(&self.read) {
            self.read += p.len() as u64;
            out.extend(p);
        }
        out
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Connected,
    NewToken(Vec<u8>),
    Stream { id: u64, data: Vec<u8>, fin: bool },
    Reset { id: u64, code: u64 },
    Stopped { id: u64, code: u64 },
    Datagram(Vec<u8>),
    Closed { code: u64, reason: Vec<u8> },
}
#[derive(Default)]
struct Stream {
    rx: Reassembly,
    highest: u64,
    end: Option<u64>,
    delivered: bool,
    reset: bool,
    rx_limit: u64,
    tx: VecDeque<u8>,
    sent: u64,
    tx_limit: u64,
    fin: bool,
    tx_done: bool,
    reset_sent: bool,
    scheduled: bool,
    blocked_at: Option<u64>,
    returned: u64,
    count_returned: bool,
    consumed_end: bool,
    stopped: bool,
}
pub(super) struct Streams {
    server: bool,
    pub local: TransportParams,
    pub peer: TransportParams,
    data: BTreeMap<u64, Stream>,
    next: [u64; 2],
    peer_open: [u64; 2],
    active: VecDeque<u64>,
    received: u64,
    sent: u64,
    blocked_at: Option<u64>,
    stream_blocked: [Option<u64>; 2],
}
fn window(p: &TransportParams, uni: bool, local_sender: bool) -> u64 {
    if uni {
        p.uni_data
    } else if local_sender {
        p.bidi_remote
    } else {
        p.bidi_local
    }
}
impl Streams {
    pub fn new(server: bool, local: TransportParams) -> Self {
        Self {
            server,
            peer: Default::default(),
            local,
            data: Default::default(),
            next: [0, 0],
            peer_open: [0, 0],
            active: Default::default(),
            received: 0,
            blocked_at: None,
            stream_blocked: [None, None],
            sent: 0,
        }
    }
    fn entry(&mut self, id: u64, tx: bool) -> Result<&mut Stream> {
        let mine = id & 1 == u64::from(self.server);
        let uni = id & 2 != 0;
        let dir = uni as usize;
        if id > MAX_VARINT || uni && mine != tx {
            return Err(invalid("wrong stream direction"));
        }
        let index = id >> 2;
        if mine && index >= self.next[dir] {
            return Err(invalid("unopened local stream"));
        }
        if !mine {
            let limit = if uni { self.local.uni_streams } else { self.local.bidi_streams };
            if index >= limit || tx && index >= self.peer_open[dir] {
                return Err(invalid("unopened peer stream"));
            }
            self.peer_open[dir] = self.peer_open[dir].max(index + 1);
        }
        let rx_limit = window(&self.local, uni, !mine);
        let tx_limit = window(&self.peer, uni, mine);
        Ok(self.data.entry(id).or_insert_with(|| Stream { rx_limit, tx_limit, ..Default::default() }))
    }
    pub fn open(&mut self, uni: bool) -> Result<u64> {
        let d = uni as usize;
        let n = self.next[d];
        let limit = if uni { self.peer.uni_streams } else { self.peer.bidi_streams };
        if n >= limit {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        self.next[d] += 1;
        Ok(n * 4 + (d as u64) * 2 + u64::from(self.server))
    }
    pub fn blocked_streams(&mut self, uni: bool) -> Option<Frame> {
        let limit = if uni { self.peer.uni_streams } else { self.peer.bidi_streams };
        (self.stream_blocked[uni as usize].replace(limit) != Some(limit))
            .then_some(Frame::StreamsBlocked { uni, max: limit })
    }
    pub fn observe_peer_control(&mut self, id: u64) -> Result<()> {
        // Peer-initiated bidirectional streams may first be observed in
        // STOP_SENDING or MAX_STREAM_DATA before their first STREAM.
        if id & 3 == u64::from(!self.server) {
            self.entry(id, false)?;
        }
        Ok(())
    }
    pub fn receive_limit(&mut self, id: u64) -> Result<u64> {
        Ok(self.entry(id, false)?.rx_limit)
    }
    pub fn write(&mut self, id: u64, data: &[u8], fin: bool) -> Result<()> {
        let s = self.entry(id, true)?;
        if s.fin || s.tx_done {
            return Err(invalid("stream send side closed"));
        }
        if (s.tx.len() as u64).saturating_add(data.len() as u64) > MAX_VARINT - s.sent {
            return Err(invalid("stream too long"));
        }
        s.tx.extend(data);
        s.fin = fin;
        if !s.scheduled {
            s.scheduled = true;
            self.active.push_back(id);
        }
        Ok(())
    }
    pub fn has_pending(&self) -> bool { !self.active.is_empty() }
    pub fn next_frame(&mut self) -> Option<Frame> {
        let count = self.active.len();
        for _ in 0..count {
            let id = self.active.pop_front()?;
            let s = self.data.get_mut(&id)?;
            if s.tx_done {
                s.scheduled = false;
                continue;
            }
            let n = (s.tx.len().min(1024) as u64).min(s.tx_limit - s.sent).min(self.peer.max_data - self.sent)
                as usize;
            let fin = s.fin && n == s.tx.len();
            if n == 0 && !fin {
                if !s.tx.is_empty() {
                    self.active.push_back(id);
                    if self.sent == self.peer.max_data && self.blocked_at != Some(self.sent) {
                        self.blocked_at = Some(self.sent);
                        return Some(Frame::DataBlocked(self.sent));
                    }
                    if s.sent == s.tx_limit && s.blocked_at != Some(s.sent) {
                        s.blocked_at = Some(s.sent);
                        return Some(Frame::StreamDataBlocked(id, s.sent));
                    }
                } else {
                    s.scheduled = false;
                }
                continue;
            }
            let offset = s.sent;
            s.sent += n as u64;
            self.sent += n as u64;
            let data = s.tx.drain(..n).collect();
            s.tx_done = fin;
            if !s.tx.is_empty() {
                self.active.push_back(id);
            } else {
                s.scheduled = false;
            }
            return Some(Frame::Stream { id, offset, fin, data });
        }
        None
    }
    pub fn receive(
        &mut self,
        id: u64,
        offset: u64,
        data: Vec<u8>,
        fin: bool,
        reset: Option<u64>,
    ) -> Result<Option<Event>> {
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|n| *n <= MAX_VARINT)
            .ok_or_else(|| invalid("stream end overflow"))?;
        let remaining = self.local.max_data - self.received;
        let s = self.entry(id, false)?;
        if end > s.rx_limit || end.saturating_sub(s.highest) > remaining {
            return Err(invalid("stream flow control exceeded"));
        }
        if s.end.is_some_and(|size| end > size || fin && end != size) || fin && end < s.highest {
            return Err(invalid("inconsistent final size"));
        }
        if fin {
            s.end = Some(end);
        }
        let delta = end.saturating_sub(s.highest);
        s.highest = s.highest.max(end);
        let event = if s.delivered {
            None
        } else if let Some(code) = reset {
            s.reset = true;
            s.delivered = true;
            s.rx.parts.clear();
            Some(Event::Reset { id, code })
        } else {
            // The common case is already contiguous. Pass the decoded
            // STREAM allocation on without going through the gap map.
            let data = if offset == s.rx.read && s.rx.parts.is_empty() {
                s.rx.read = end;
                data
            } else {
                s.rx.insert(offset, &data)?;
                s.rx.drain()
            };
            let fin = s.end == Some(s.rx.read);
            s.delivered = fin;
            (fin || !data.is_empty()).then_some(Event::Stream { id, data, fin })
        };
        self.received += delta;
        Ok(event)
    }
    pub fn credit(&mut self, id: u64, n: u64, end: bool, control: &mut VecDeque<Frame>) {
        let Some(s) = self.data.get_mut(&id) else { return };
        s.consumed_end |= end;
        let n = if s.reset && end { s.highest.saturating_sub(s.returned) } else { n };
        s.returned += n;

        let uni = id & 2 != 0;
        let mine = id & 1 == u64::from(self.server);
        if !s.delivered && n > 0 {
            s.rx_limit = (s.rx_limit + n).min(MAX_VARINT);
            control.push_back(Frame::MaxStreamData(id, s.rx_limit));
        }
        if n > 0 {
            self.local.max_data = (self.local.max_data + n).min(MAX_VARINT);
            control.push_back(Frame::MaxData(self.local.max_data));
        }
        if !mine && s.consumed_end && (uni || s.tx_done) && !s.count_returned {
            let limit = if uni { &mut self.local.uni_streams } else { &mut self.local.bidi_streams };
            *limit = (*limit + 1).min(1 << 60);
            s.count_returned = true;
            control.push_back(Frame::MaxStreams { uni, max: *limit });
        }
    }
    pub fn reset(&mut self, id: u64, code: u64) -> Result<Option<Frame>> {
        let s = self.entry(id, true)?;
        if s.reset_sent || s.tx_done {
            return Ok(None);
        }
        s.tx.clear();
        s.tx_done = true;
        s.reset_sent = true;
        Ok(Some(Frame::ResetStream { id, code, size: s.sent }))
    }
    pub fn stop(&mut self, id: u64) -> Result<bool> {
        let s = self.entry(id, false)?;
        let send = !s.stopped && !s.delivered;
        s.stopped = true;
        Ok(send)
    }
    pub fn send_finished(&mut self, id: u64) -> Result<bool> {
        let s = self.entry(id, true)?;
        Ok(s.fin || s.tx_done)
    }
    pub fn max_stream_data(&mut self, id: u64, n: u64) -> Result<()> {
        let s = self.entry(id, true)?;
        s.tx_limit = s.tx_limit.max(n);
        Ok(())
    }
    pub fn retransmit(&self, f: &Frame) -> bool {
        match f {
            Frame::Stream { id, .. } => self.data.get(id).is_some_and(|s| !s.reset_sent),
            _ => true,
        }
    }
}

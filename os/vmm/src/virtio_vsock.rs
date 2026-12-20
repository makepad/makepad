//! A VirtIO socket device (device ID 19): the only channel between the Linux guest and
//! MakepadOS. Host CID 2, guest CID 3; queue 0 carries host-to-guest packets, queue 1
//! guest-to-host, queue 2 (events) stays idle.
//!
//! The guest connects; the host never does. Only the closed port table
//! ([`VSOCK_ALLOWED_PORTS`], served by Slice 3's bridge) can be listened on, and the guest gets
//! an immediate `VSOCK_OP_RST` for anything else: another port, a destination CID other than
//! the host, a payload above [`VSOCK_MAX_PAYLOAD`], a connection past [`MAX_VSOCK_CONNS`], or
//! bytes beyond the credit it was given. A rejected packet's payload is never copied.
//!
//! Credit (VirtIO 1.2 §5.10.6.3): the host advertises `VSOCK_BUF_ALLOC` per stream and only
//! advances `fwd_cnt` as the host service drains bytes, so a guest can hold at most that much
//! host memory per stream, and 64 streams in all.

use std::collections::VecDeque;

use crate::guest_mem::GuestMemory;
use crate::snapshot::{save_count, save_deque, SaveState, SnapError, StateReader};
use crate::virtio_mmio::{config_bytes, ChainReader, ChainWriter, QueueError, VirtioDevice, Virtqueue, VIRTIO_ID_VSOCK};
use crate::vsock_bridge::PORT_AGENT;

pub const VSOCK_CID_HOST: u64 = 2;
pub const VSOCK_GUEST_CID: u64 = 3;
/// The closed port capability table (plan §3.1): agent protocol, browser gate, clipboard,
/// workspace, AI services.
pub const VSOCK_ALLOWED_PORTS: [u32; 5] = [5000, 5001, 5002, 5003, 5004];
pub const MAX_VSOCK_CONNS: usize = 64;
pub const VSOCK_MAX_PAYLOAD: usize = 64 * 1024;
pub const VSOCK_BUF_ALLOC: u32 = 256 * 1024;
/// Replies (RESPONSE, RST, CREDIT_UPDATE) waiting for guest receive buffers. When this many
/// wait, the device stops taking guest packets until the guest gives buffers: backpressure,
/// so a guest that floods requests without reading cannot grow host memory.
const MAX_PENDING_REPLIES: usize = 1024;

pub const VSOCK_HDR_LEN: usize = 44;
pub const VSOCK_TYPE_STREAM: u16 = 1;
pub const VSOCK_OP_REQUEST: u16 = 1;
pub const VSOCK_OP_RESPONSE: u16 = 2;
pub const VSOCK_OP_RST: u16 = 3;
pub const VSOCK_OP_SHUTDOWN: u16 = 4;
pub const VSOCK_OP_RW: u16 = 5;
pub const VSOCK_OP_CREDIT_UPDATE: u16 = 6;
pub const VSOCK_OP_CREDIT_REQUEST: u16 = 7;

/// The 44-byte `virtio_vsock_hdr`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VsockHdr {
    pub src_cid: u64,
    pub dst_cid: u64,
    pub src_port: u32,
    pub dst_port: u32,
    pub len: u32,
    pub kind: u16,
    pub op: u16,
    pub flags: u32,
    pub buf_alloc: u32,
    pub fwd_cnt: u32,
}

impl VsockHdr {
    pub fn decode(b: &[u8; VSOCK_HDR_LEN]) -> Self {
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let u64_at = |i: usize| u64::from(u32_at(i)) | (u64::from(u32_at(i + 4)) << 32);
        Self {
            src_cid: u64_at(0),
            dst_cid: u64_at(8),
            src_port: u32_at(16),
            dst_port: u32_at(20),
            len: u32_at(24),
            kind: u16::from_le_bytes([b[28], b[29]]),
            op: u16::from_le_bytes([b[30], b[31]]),
            flags: u32_at(32),
            buf_alloc: u32_at(36),
            fwd_cnt: u32_at(40),
        }
    }

    pub fn encode(&self) -> [u8; VSOCK_HDR_LEN] {
        let mut b = [0u8; VSOCK_HDR_LEN];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.kind.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }
}

/// A stream the guest opened to a host port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VsockConnId {
    pub guest_port: u32,
    pub host_port: u32,
}

struct VsockConn {
    id: VsockConnId,
    /// Guest-to-host bytes the host has not read yet.
    inbound: VecDeque<u8>,
    /// Host-to-guest bytes not yet placed in the guest's buffers.
    outbound: VecDeque<u8>,
    /// Bytes the host has read from `inbound`, ever.
    fwd_cnt: u32,
    /// Bytes sent to the guest, ever.
    tx_cnt: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    /// The guest shut the stream down; the host may still read what is left.
    peer_closed: bool,
    /// The host read since the guest last heard its credit.
    credit_stale: bool,
}

impl VsockConn {
    fn is_open(&self) -> bool {
        !self.peer_closed || !self.inbound.is_empty()
    }

    /// Bytes the guest still has room for.
    fn peer_credit(&self) -> u32 {
        self.peer_buf_alloc.saturating_sub(self.tx_cnt.wrapping_sub(self.peer_fwd_cnt))
    }
}

/// Counters of what the device refused, for the host's logs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VsockStats {
    pub rst_unlisted_port: u64,
    pub rst_bad_cid: u64,
    pub rst_oversized: u64,
    pub rst_conn_limit: u64,
    pub rst_over_credit: u64,
    pub rst_not_stream: u64,
}

pub struct VirtioVsockDevice {
    guest_cid: u64,
    listening: Vec<u32>,
    conns: Vec<VsockConn>,
    accepted: VecDeque<VsockConnId>,
    replies: VecDeque<VsockHdr>,
    pub stats: VsockStats,
}

crate::snapshot::state_fields!(VsockConnId { guest_port, host_port });
crate::snapshot::state_fields!(VsockStats {
    rst_unlisted_port, rst_bad_cid, rst_oversized, rst_conn_limit, rst_over_credit, rst_not_stream
});

impl SaveState for VirtioVsockDevice {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        // Only the agent service can be reattached. Other services have host-side
        // state, e.g. a clipboard or an open workspace file, outside the snapshot.
        if self.conns.iter().any(|c| c.id.host_port != PORT_AGENT && c.is_open()) {
            return Err(SnapError::Busy);
        }
        self.guest_cid.save(out)?;
        save_count(out, self.listening.len())?;
        for port in &self.listening {
            port.save(out)?;
        }
        save_count(out, self.conns.len())?;
        for conn in &self.conns {
            if conn.outbound.len() > VSOCK_BUF_ALLOC as usize {
                return Err(SnapError::Busy);
            }
            conn.id.save(out)?;
            save_deque(out, &conn.inbound)?;
            save_deque(out, &conn.outbound)?;
            conn.fwd_cnt.save(out)?;
            conn.tx_cnt.save(out)?;
            conn.peer_buf_alloc.save(out)?;
            conn.peer_fwd_cnt.save(out)?;
            conn.peer_closed.save(out)?;
            conn.credit_stale.save(out)?;
        }
        save_count(out, self.accepted.len())?;
        for id in &self.accepted {
            id.save(out)?;
        }
        save_count(out, self.replies.len())?;
        for reply in &self.replies {
            out.extend_from_slice(&reply.encode());
        }
        self.stats.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        let mut dev = Self::new(r.read()?);
        for _ in 0..r.count(VSOCK_ALLOWED_PORTS.len())? {
            let port = r.read()?;
            if dev.listening.contains(&port) || !dev.listen(port) {
                return Err(SnapError::Invalid);
            }
        }
        for _ in 0..r.count(MAX_VSOCK_CONNS)? {
            let id: VsockConnId = r.read()?;
            if !dev.listening.contains(&id.host_port) || dev.conns.iter().any(|c| c.id == id) {
                return Err(SnapError::Invalid);
            }
            let conn = VsockConn {
                id,
                inbound: r.deque(VSOCK_BUF_ALLOC as usize)?,
                outbound: r.deque(VSOCK_BUF_ALLOC as usize)?,
                fwd_cnt: r.read()?,
                tx_cnt: r.read()?,
                peer_buf_alloc: r.read()?,
                peer_fwd_cnt: r.read()?,
                peer_closed: r.read()?,
                credit_stale: r.read()?,
            };
            if (conn.peer_closed && !conn.outbound.is_empty()) || (id.host_port != PORT_AGENT && conn.is_open()) {
                return Err(SnapError::Invalid);
            }
            dev.conns.push(conn);
        }
        for _ in 0..r.count(MAX_VSOCK_CONNS)? {
            let id = r.read()?;
            if dev.accepted.contains(&id) || !dev.conns.iter().any(|c| c.id == id) {
                return Err(SnapError::Invalid);
            }
            dev.accepted.push_back(id);
        }
        // The host can close every active stream after guest TX is backpressured.
        for _ in 0..r.count(MAX_PENDING_REPLIES + MAX_VSOCK_CONNS)? {
            let hdr = VsockHdr::decode(r.take(VSOCK_HDR_LEN)?.try_into().map_err(|_| SnapError::Truncated)?);
            if !matches!(hdr.op, VSOCK_OP_RESPONSE | VSOCK_OP_RST | VSOCK_OP_CREDIT_UPDATE)
                || hdr != dev.reply(hdr.src_port, hdr.dst_port, hdr.op, hdr.fwd_cnt) {
                return Err(SnapError::Invalid);
            }
            dev.replies.push_back(hdr);
        }
        dev.stats.load(r)?;
        *self = dev;
        Ok(())
    }
}

impl VirtioVsockDevice {
    pub fn new(guest_cid: u64) -> Self {
        Self { guest_cid, listening: Vec::new(), conns: Vec::new(), accepted: VecDeque::new(), replies: VecDeque::new(), stats: VsockStats::default() }
    }

    /// Lets the guest connect to `port`. Only ports of the closed table can be opened.
    pub fn listen(&mut self, port: u32) -> bool {
        if !VSOCK_ALLOWED_PORTS.contains(&port) {
            return false;
        }
        if !self.listening.contains(&port) {
            self.listening.push(port);
        }
        true
    }

    /// The next stream the guest opened.
    pub fn accept(&mut self) -> Option<VsockConnId> {
        self.accepted.pop_front()
    }

    pub fn conn_count(&self) -> usize {
        self.conns.len()
    }

    /// An already accepted, connected agent. Ambiguous templates cannot be resumed.
    pub fn saved_agent(&self) -> Result<VsockConnId, SnapError> {
        let mut live = self.conns.iter().filter(|c| c.is_open());
        let conn = live.next().ok_or(SnapError::Invalid)?;
        if conn.peer_closed || conn.id.host_port != PORT_AGENT || live.next().is_some() || !self.accepted.is_empty() {
            return Err(SnapError::Busy);
        }
        Ok(conn.id)
    }

    fn conn_mut(&mut self, id: VsockConnId) -> Option<&mut VsockConn> {
        self.conns.iter_mut().find(|conn| conn.id == id)
    }

    /// Whether the stream is open, or closed by the guest with bytes still to read.
    pub fn is_open(&self, id: VsockConnId) -> bool {
        self.conns.iter().any(|conn| conn.id == id && conn.is_open())
    }

    /// Takes up to `max` bytes the guest sent on `id`; the guest hears the freed credit.
    pub fn recv(&mut self, id: VsockConnId, max: usize) -> Vec<u8> {
        let Some(conn) = self.conn_mut(id) else { return Vec::new() };
        let take = max.min(conn.inbound.len());
        let data: Vec<u8> = conn.inbound.drain(..take).collect();
        conn.fwd_cnt = conn.fwd_cnt.wrapping_add(take as u32);
        conn.credit_stale |= take > 0;
        data
    }

    /// Queues bytes for the guest on `id`; they leave as the guest's credit and buffers allow.
    pub fn send(&mut self, id: VsockConnId, data: &[u8]) -> bool {
        match self.conn_mut(id).filter(|conn| !conn.peer_closed) {
            Some(conn) => {
                conn.outbound.extend(data);
                true
            }
            None => false,
        }
    }

    /// Host-to-guest bytes still waiting on `id`.
    pub fn pending_out(&self, id: VsockConnId) -> usize {
        self.conns.iter().find(|conn| conn.id == id).map_or(0, |conn| conn.outbound.len())
    }

    /// Closes the stream from the host side.
    pub fn close(&mut self, id: VsockConnId) {
        if let Some(index) = self.conns.iter().position(|conn| conn.id == id) {
            let conn = self.conns.remove(index);
            self.accepted.retain(|&pending| pending != id);
            self.replies.push_back(self.reply(conn.id.host_port, conn.id.guest_port, VSOCK_OP_RST, conn.fwd_cnt));
        }
    }

    fn reply(&self, host_port: u32, guest_port: u32, op: u16, fwd_cnt: u32) -> VsockHdr {
        VsockHdr {
            src_cid: VSOCK_CID_HOST,
            dst_cid: self.guest_cid,
            src_port: host_port,
            dst_port: guest_port,
            len: 0,
            kind: VSOCK_TYPE_STREAM,
            op,
            flags: 0,
            buf_alloc: VSOCK_BUF_ALLOC,
            fwd_cnt,
        }
    }

    /// Answers `header` with RST and forgets its stream, if any. An RST is never answered.
    fn reset_stream(&mut self, header: &VsockHdr) {
        let id = VsockConnId { guest_port: header.src_port, host_port: header.dst_port };
        self.conns.retain(|conn| conn.id != id);
        self.accepted.retain(|&pending| pending != id);
        if header.op != VSOCK_OP_RST {
            self.replies.push_back(self.reply(header.dst_port, header.src_port, VSOCK_OP_RST, 0));
        }
    }

    /// Checks a guest header before its payload is read. `false`: the packet was refused
    /// (and answered with RST); its payload must not be read.
    fn admit(&mut self, header: &VsockHdr, carried: u64) -> bool {
        if header.dst_cid != VSOCK_CID_HOST || header.src_cid != self.guest_cid {
            self.stats.rst_bad_cid = self.stats.rst_bad_cid.saturating_add(1);
        } else if header.len as usize > VSOCK_MAX_PAYLOAD || u64::from(header.len) > carried {
            self.stats.rst_oversized = self.stats.rst_oversized.saturating_add(1);
        } else if header.kind != VSOCK_TYPE_STREAM {
            self.stats.rst_not_stream = self.stats.rst_not_stream.saturating_add(1);
        } else {
            return true;
        }
        self.reset_stream(header);
        false
    }

    /// One admitted packet from the guest.
    fn guest_packet(&mut self, header: VsockHdr, payload: &[u8]) {
        let id = VsockConnId { guest_port: header.src_port, host_port: header.dst_port };
        let known = self.conns.iter().position(|conn| conn.id == id);
        if let Some(index) = known {
            let conn = &mut self.conns[index];
            conn.peer_buf_alloc = header.buf_alloc;
            conn.peer_fwd_cnt = header.fwd_cnt;
        }
        match (header.op, known) {
            (VSOCK_OP_REQUEST, None) => {
                if !self.listening.contains(&id.host_port) {
                    self.stats.rst_unlisted_port = self.stats.rst_unlisted_port.saturating_add(1);
                    self.reset_stream(&header);
                } else if self.conns.len() >= MAX_VSOCK_CONNS {
                    self.stats.rst_conn_limit = self.stats.rst_conn_limit.saturating_add(1);
                    self.reset_stream(&header);
                } else {
                    self.conns.push(VsockConn {
                        id,
                        inbound: VecDeque::new(),
                        outbound: VecDeque::new(),
                        fwd_cnt: 0,
                        tx_cnt: 0,
                        peer_buf_alloc: header.buf_alloc,
                        peer_fwd_cnt: header.fwd_cnt,
                        peer_closed: false,
                        credit_stale: false,
                    });
                    self.accepted.push_back(id);
                    self.replies.push_back(self.reply(id.host_port, id.guest_port, VSOCK_OP_RESPONSE, 0));
                }
            }
            (VSOCK_OP_RW, Some(index)) => {
                let conn = &mut self.conns[index];
                // The guest was told how much room there is; past it the stream breaks
                // rather than the buffer growing.
                if conn.peer_closed || conn.inbound.len() + payload.len() > VSOCK_BUF_ALLOC as usize {
                    self.stats.rst_over_credit = self.stats.rst_over_credit.saturating_add(1);
                    self.reset_stream(&header);
                } else {
                    conn.inbound.extend(payload);
                }
            }
            (VSOCK_OP_SHUTDOWN, Some(index)) => {
                let conn = &mut self.conns[index];
                conn.peer_closed = true;
                conn.outbound.clear();
                let fwd_cnt = conn.fwd_cnt;
                self.replies.push_back(self.reply(id.host_port, id.guest_port, VSOCK_OP_RST, fwd_cnt));
            }
            (VSOCK_OP_RST, Some(index)) => {
                self.conns[index].peer_closed = true;
                self.conns[index].outbound.clear();
            }
            (VSOCK_OP_CREDIT_REQUEST, Some(index)) => self.conns[index].credit_stale = true,
            (VSOCK_OP_CREDIT_UPDATE, Some(_)) | (VSOCK_OP_RST, None) => {}
            // A duplicate REQUEST, or anything else with no stream to belong to.
            _ => self.reset_stream(&header),
        }
    }

    /// The next packet for the guest that fits `room` bytes of payload.
    fn next_for_guest(&mut self, room: usize) -> Option<(VsockHdr, Vec<u8>)> {
        if let Some(header) = self.replies.pop_front() {
            return Some((header, Vec::new()));
        }
        // Streams the guest closed and the host emptied are forgotten.
        self.conns.retain(|conn| {
            if conn.is_open() {
                return true;
            }
            self.accepted.retain(|&pending| pending != conn.id);
            false
        });
        if let Some(index) = self.conns.iter().position(|conn| conn.credit_stale) {
            let conn = &mut self.conns[index];
            conn.credit_stale = false;
            let (id, fwd_cnt) = (conn.id, conn.fwd_cnt);
            return Some((self.reply(id.host_port, id.guest_port, VSOCK_OP_CREDIT_UPDATE, fwd_cnt), Vec::new()));
        }
        let index = self.conns.iter().position(|conn| !conn.outbound.is_empty() && conn.peer_credit() > 0)?;
        let conn = &mut self.conns[index];
        let take = room.min(VSOCK_MAX_PAYLOAD).min(conn.peer_credit() as usize).min(conn.outbound.len());
        if take == 0 {
            return None;
        }
        let payload: Vec<u8> = conn.outbound.drain(..take).collect();
        conn.tx_cnt = conn.tx_cnt.wrapping_add(take as u32);
        let (id, fwd_cnt) = (conn.id, conn.fwd_cnt);
        let mut header = self.reply(id.host_port, id.guest_port, VSOCK_OP_RW, fwd_cnt);
        header.len = take as u32;
        Some((header, payload))
    }

    fn has_for_guest(&self) -> bool {
        !self.replies.is_empty() || self.conns.iter().any(|conn| conn.credit_stale || (!conn.outbound.is_empty() && conn.peer_credit() > 0))
    }
}

impl VirtioDevice for VirtioVsockDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_VSOCK
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_count(&self) -> usize {
        3
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        config_bytes(&self.guest_cid.to_le_bytes(), offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let mut used = false;
        // Guest to host, while there is room to answer.
        while self.replies.len() < MAX_PENDING_REPLIES {
            let Some(chain) = queues[1].pop(mem)? else { break };
            let mut reader = ChainReader::new(&chain.readable);
            let mut raw = [0u8; VSOCK_HDR_LEN];
            if reader.read(mem, &mut raw)? == VSOCK_HDR_LEN {
                let header = VsockHdr::decode(&raw);
                if self.admit(&header, reader.remaining()) {
                    let mut payload = vec![0u8; header.len as usize];
                    reader.read(mem, &mut payload)?;
                    self.guest_packet(header, &payload);
                }
            }
            queues[1].push_used(mem, chain.head, 0)?;
            used = true;
        }
        // Host to guest: a buffer is taken only when there is a packet for it.
        while self.has_for_guest() {
            let Some(chain) = queues[0].pop(mem)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            if writer.remaining() >= VSOCK_HDR_LEN as u64 {
                let room = writer.remaining() as usize - VSOCK_HDR_LEN;
                if let Some((header, payload)) = self.next_for_guest(room) {
                    writer.write(mem, &header.encode())?;
                    writer.write(mem, &payload)?;
                }
            }
            queues[0].push_used(mem, chain.head, writer.written())?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.conns.clear();
        self.accepted.clear();
        self.replies.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::test_driver::{bring_up, notify, TestQueue};
    use crate::virtio_mmio::{status, MmioDevice, VirtioMmio, INT_CONFIG};

    const TX_BUF: u64 = 0x40000;
    const RX_BUF: u64 = 0x60000;
    const RX_LEN: u32 = 4096;

    struct Guest {
        mem: GuestMemory,
        dev: VirtioMmio<VirtioVsockDevice>,
        rx: TestQueue,
        tx: TestQueue,
        posted: Vec<u16>,
        rx_slot: u64,
    }

    impl Guest {
        fn new() -> Self {
            let mut mem = GuestMemory::new();
            mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();
            let mut dev = VirtioMmio::new(VirtioVsockDevice::new(VSOCK_GUEST_CID));
            for port in [5000, 5001, 5002] {
                assert!(dev.device_mut().listen(port));
            }
            let mut queues = bring_up(&mut dev, &mut mem, 3, 0x10000).into_iter();
            let (rx, tx) = (queues.next().unwrap(), queues.next().unwrap());
            Self { mem, dev, rx, tx, posted: Vec::new(), rx_slot: 0 }
        }

        /// Keeps four receive buffers posted, lets the device run and returns every packet
        /// it delivered.
        fn deliver(&mut self) -> Vec<(VsockHdr, Vec<u8>)> {
            while self.posted.len() < 4 {
                let gpa = RX_BUF + (self.rx_slot % 8) * u64::from(RX_LEN);
                self.rx_slot += 1;
                let head = self.rx.push(&mut self.mem, &[(gpa, RX_LEN, true)]);
                self.posted.push(head);
            }
            self.dev.poll(&mut self.mem);
            let mut out = Vec::new();
            while let Some((head, written)) = self.rx.pop_used(&self.mem) {
                let index = self.posted.iter().position(|&h| h == head).expect("a posted buffer");
                self.posted.remove(index);
                let gpa = self.mem.read_u64(self.rx.desc + 16 * u64::from(head)).unwrap();
                let mut raw = [0u8; VSOCK_HDR_LEN];
                self.mem.read_bytes(gpa, &mut raw).unwrap();
                let hdr = VsockHdr::decode(&raw);
                assert_eq!(written as usize, VSOCK_HDR_LEN + hdr.len as usize);
                let payload = self.mem.slice(gpa + VSOCK_HDR_LEN as u64, u64::from(hdr.len)).unwrap().to_vec();
                out.push((hdr, payload));
            }
            out
        }

        /// Sends one packet from the guest and returns what came back.
        fn send(&mut self, op: u16, guest_port: u32, host_port: u32, payload: &[u8]) -> Vec<(VsockHdr, Vec<u8>)> {
            let hdr = VsockHdr { src_cid: VSOCK_GUEST_CID, dst_cid: VSOCK_CID_HOST, src_port: guest_port, dst_port: host_port, len: payload.len() as u32, kind: VSOCK_TYPE_STREAM, op, flags: 0, buf_alloc: 64 * 1024, fwd_cnt: 0 };
            self.send_raw(hdr, payload)
        }

        fn send_raw(&mut self, hdr: VsockHdr, payload: &[u8]) -> Vec<(VsockHdr, Vec<u8>)> {
            self.mem.write_bytes(TX_BUF, &hdr.encode()).unwrap();
            self.mem.write_bytes(TX_BUF + 64, payload).unwrap();
            let mut chain = vec![(TX_BUF, VSOCK_HDR_LEN as u32, false)];
            if !payload.is_empty() {
                chain.push((TX_BUF + 64, payload.len() as u32, false));
            }
            self.tx.push(&mut self.mem, &chain);
            notify(&mut self.dev, &mut self.mem, 1);
            assert!(self.tx.pop_used(&self.mem).is_some(), "tx chain returned");
            self.deliver()
        }
    }

    fn ops(packets: &[(VsockHdr, Vec<u8>)]) -> Vec<u16> {
        packets.iter().map(|(h, _)| h.op).collect()
    }

    #[test]
    fn snapshot_preserves_streams_credit_and_pending_replies() {
        let mut dev = VirtioVsockDevice::new(17);
        assert!(dev.listen(PORT_AGENT));
        let mut header = VsockHdr {
            src_port: 40000, dst_port: PORT_AGENT, op: VSOCK_OP_REQUEST, buf_alloc: 4096,
            ..VsockHdr::default()
        };
        dev.guest_packet(header, &[]);
        let id = dev.accept().unwrap();
        assert_eq!(dev.next_for_guest(64).unwrap().0.op, VSOCK_OP_RESPONSE);
        assert!(dev.send(id, b"reply"));
        assert_eq!(dev.next_for_guest(2).unwrap().1, b"re");
        header.fwd_cnt = 1;
        dev.guest_packet(VsockHdr { op: VSOCK_OP_RW, ..header }, b"request");
        assert_eq!(dev.recv(id, 3), b"req");
        dev.guest_packet(VsockHdr { src_port: 40001, ..header }, &[]);
        dev.guest_packet(VsockHdr { dst_port: 1, ..header }, &[]);
        let mut restored = VirtioVsockDevice::new(VSOCK_GUEST_CID);
        crate::snapshot::round_trip(&dev, &mut restored);
        assert_eq!(restored.stats.rst_unlisted_port, 1);
        assert_eq!(restored.accept().unwrap().guest_port, 40001);
        assert_eq!(restored.next_for_guest(64).unwrap().0.op, VSOCK_OP_RESPONSE);
        assert_eq!(restored.next_for_guest(64).unwrap().0.op, VSOCK_OP_RST);
        assert_eq!(restored.next_for_guest(64).unwrap().0.fwd_cnt, 3);
        assert_eq!(restored.next_for_guest(64).unwrap().1, b"ply");
        assert_eq!(restored.recv(id, 64), b"uest");
    }

    #[test]
    fn snapshot_refuses_live_host_services() {
        for port in [5001, 5002, 5003, 5004] {
            let mut dev = VirtioVsockDevice::new(VSOCK_GUEST_CID);
            assert!(dev.listen(port));
            dev.guest_packet(VsockHdr { src_port: 40000, dst_port: port, op: VSOCK_OP_REQUEST, ..VsockHdr::default() }, &[]);
            assert_eq!(dev.save(&mut Vec::new()), Err(SnapError::Busy));
            let id = dev.accept().unwrap();
            assert_eq!(dev.save(&mut Vec::new()), Err(SnapError::Busy));
            dev.close(id);
            assert!(dev.save(&mut Vec::new()).is_ok());
        }
    }

    #[test]
    fn snapshot_checks_stream_counts_and_buffers_before_copying() {
        let mut dev = VirtioVsockDevice::new(VSOCK_GUEST_CID);
        assert!(dev.listen(PORT_AGENT));
        dev.guest_packet(VsockHdr { src_port: 40000, dst_port: PORT_AGENT, op: VSOCK_OP_REQUEST, ..VsockHdr::default() }, &[]);
        let mut bytes = Vec::new();
        dev.save(&mut bytes).unwrap();
        let mut restored = VirtioVsockDevice::new(VSOCK_GUEST_CID);
        for end in 0..bytes.len() {
            assert!(restored.load(&mut StateReader::new(&bytes[..end])).is_err());
        }
        // CID, listening count and port, connection count, guest/host ports.
        let count = 8 + 4 + 4;
        let inbound = count + 4 + 8;
        bytes[inbound..inbound + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(restored.load(&mut StateReader::new(&bytes)), Err(SnapError::Invalid));
        bytes[inbound..inbound + 4].fill(0);
        bytes[count..count + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(restored.load(&mut StateReader::new(&bytes)), Err(SnapError::Invalid));
    }

    #[test]
    fn virtio_vsock_handshake_credit_mux_and_hostile_chains() {
        let mut g = Guest::new();
        assert_eq!(g.dev.mmio_read(0x100, 8), VSOCK_GUEST_CID, "config space holds the guest CID");
        assert!(!g.dev.device_mut().listen(9999), "ports outside the closed table cannot be listened on");

        // REQUEST -> RESPONSE on three ports, accepted by the host in order.
        let mut ids = Vec::new();
        for (i, port) in [5000u32, 5001, 5002].into_iter().enumerate() {
            let replies = g.send(VSOCK_OP_REQUEST, 40000 + i as u32, port, &[]);
            assert_eq!(ops(&replies), [VSOCK_OP_RESPONSE], "RESPONSE on port {port}");
            let (hdr, _) = replies[0];
            assert_eq!((hdr.src_cid, hdr.dst_cid, hdr.src_port, hdr.dst_port), (VSOCK_CID_HOST, VSOCK_GUEST_CID, port, 40000 + i as u32));
            assert_eq!(hdr.buf_alloc, VSOCK_BUF_ALLOC, "host advertises its window");
            ids.push(g.dev.device_mut().accept().expect("accepted"));
        }
        assert_eq!(ids[1], VsockConnId { guest_port: 40001, host_port: 5001 });

        // RW guest -> host is muxed by port; the host's read frees credit, sent as CREDIT_UPDATE.
        assert!(g.send(VSOCK_OP_RW, 40001, 5001, b"hello").is_empty(), "RW needs no reply");
        assert!(g.send(VSOCK_OP_RW, 40002, 5002, b"clip").is_empty());
        assert_eq!(g.dev.device_mut().recv(ids[1], 64), b"hello");
        assert_eq!(g.dev.device_mut().recv(ids[2], 64), b"clip");
        let updates = g.deliver();
        assert_eq!(ops(&updates), [VSOCK_OP_CREDIT_UPDATE, VSOCK_OP_CREDIT_UPDATE]);
        assert_eq!((updates[0].0.dst_port, updates[0].0.fwd_cnt), (40001, 5));
        assert_eq!((updates[1].0.dst_port, updates[1].0.fwd_cnt), (40002, 4));

        // RW host -> guest within the guest's credit.
        assert!(g.dev.device_mut().send(ids[0], b"world"));
        let data = g.deliver();
        assert_eq!(ops(&data), [VSOCK_OP_RW]);
        assert_eq!((data[0].0.dst_port, data[0].1.as_slice()), (40000, &b"world"[..]));

        // SHUTDOWN is answered with RST and closes the stream.
        assert_eq!(ops(&g.send(VSOCK_OP_SHUTDOWN, 40000, 5000, &[])), [VSOCK_OP_RST]);
        assert!(!g.dev.device().is_open(ids[0]));

        // Refusals: an unlisted port, a port of the table nobody listens on, another CID,
        // a payload above 64 KiB, and RW on a stream that does not exist.
        assert_eq!(ops(&g.send(VSOCK_OP_REQUEST, 41000, 9999, &[])), [VSOCK_OP_RST], "unlisted port 9999");
        assert_eq!(ops(&g.send(VSOCK_OP_REQUEST, 41001, 5003, &[])), [VSOCK_OP_RST], "port 5003 not listening");
        let mut other_cid = VsockHdr { src_cid: VSOCK_GUEST_CID, dst_cid: 7, src_port: 41002, dst_port: 5000, kind: VSOCK_TYPE_STREAM, op: VSOCK_OP_REQUEST, ..VsockHdr::default() };
        assert_eq!(ops(&g.send_raw(other_cid, &[])), [VSOCK_OP_RST], "dst_cid != 2");
        other_cid.dst_cid = VSOCK_CID_HOST;
        other_cid.op = VSOCK_OP_RW;
        other_cid.len = VSOCK_MAX_PAYLOAD as u32 + 1;
        assert_eq!(ops(&g.send_raw(other_cid, &[])), [VSOCK_OP_RST], "payload > 64 KiB");
        assert_eq!(ops(&g.send(VSOCK_OP_RW, 41003, 5001, b"x")), [VSOCK_OP_RST], "RW without a stream");
        let stats = g.dev.device().stats;
        assert_eq!((stats.rst_unlisted_port, stats.rst_bad_cid, stats.rst_oversized), (2, 1, 1));

        // At most MAX_VSOCK_CONNS streams: past that every REQUEST is reset.
        let open = g.dev.device().conn_count();
        let mut responses = 0;
        for p in 0..70u32 {
            let replies = g.send(VSOCK_OP_REQUEST, 50000 + p, 5000, &[]);
            responses += usize::from(replies[0].0.op == VSOCK_OP_RESPONSE);
        }
        assert_eq!(responses, MAX_VSOCK_CONNS - open);
        assert_eq!(g.dev.device().conn_count(), MAX_VSOCK_CONNS);
        assert_eq!(g.dev.device().stats.rst_conn_limit, (70 - (MAX_VSOCK_CONNS - open)) as u64);

        // A cyclic descriptor chain: NEEDS_RESET and a config interrupt, no panic, and the
        // device leaves the queues alone until the driver resets it.
        let desc = g.tx.desc;
        for (index, next) in [(14u64, 15u16), (15, 14)] {
            g.mem.write_u64(desc + 16 * index, TX_BUF).unwrap();
            g.mem.write_u32(desc + 16 * index + 8, VSOCK_HDR_LEN as u32).unwrap();
            g.mem.write_u16(desc + 16 * index + 12, 1).unwrap();
            g.mem.write_u16(desc + 16 * index + 14, next).unwrap();
        }
        g.tx.publish(&mut g.mem, 14);
        assert!(notify(&mut g.dev, &mut g.mem, 1), "the reset request raises the interrupt");
        assert_ne!(g.dev.status() & status::NEEDS_RESET, 0, "NEEDS_RESET set");
        assert_ne!(g.dev.mmio_read(0x60, 4) as u32 & INT_CONFIG, 0, "config interrupt");
        assert!(!g.dev.poll(&mut g.mem), "a broken device is not served");
        g.dev.mmio_write(0x70, 4, 0, &mut g.mem);
        assert_eq!(g.dev.status(), 0, "a driver reset clears NEEDS_RESET");
        assert_eq!(g.dev.device().conn_count(), 0, "and every stream");
    }
}

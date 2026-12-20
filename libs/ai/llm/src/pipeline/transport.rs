//! `MkpPipe v1` transports (`InProcPipeTransport` and `UdpPipeTransport`) plus
//! the shared reliable chunking/ACK/NACK `PipeChannel` layer.

use crate::pipeline::protocol::{
    decode_frame, decode_nack_payload, encode_frame, encode_frame_into, encode_nack_payload,
    ChunkReassembler, MessageKey, MkpPipeHeader, MsgKind, ReassembleOutcome, DEFAULT_MTU_PAYLOAD,
    FLAG_ACK_REQUESTED, MKPP_HEADER_SIZE,
};
use crate::pipeline::PipelineError;
use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Raw datagram transport abstraction backing [`PipeChannel`].
pub trait PipeTransport: Send {
    /// Local socket address identifying this endpoint.
    fn local_addr(&self) -> SocketAddr;

    /// Send one encoded `MkpPipe v1` datagram frame to `dst`.
    fn send_datagram(&self, dst: SocketAddr, frame: &[u8]) -> Result<(), PipelineError>;

    /// Receive up to one datagram frame into `buf`, waiting up to `timeout`.
    /// Returns `Ok(None)` on timeout / would-block.
    fn recv_datagram(
        &self,
        buf: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<(usize, SocketAddr)>, PipelineError>;

    /// True if Linux `SO_BUSY_POLL` low-latency polling is active on this transport.
    fn busy_poll_active(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// In-process deterministic loopback switch (`InProcPipeBus` / `InProcPipeTransport`)
// ---------------------------------------------------------------------------

/// Deterministic fault injection rule for [`InProcPipeBus`] protocol tests.
#[derive(Clone, Debug)]
pub enum InProcFault {
    /// Drop the next `remaining` frames addressed to `dst` with matching `chunk_idx`.
    DropChunk {
        dst: SocketAddr,
        chunk_idx: u16,
        remaining: usize,
    },
    /// Flip `xor_mask` at `byte_offset` in the next `remaining` frames addressed to `dst`
    /// with matching `chunk_idx`.
    CorruptChunk {
        dst: SocketAddr,
        chunk_idx: u16,
        byte_offset: usize,
        xor_mask: u8,
        remaining: usize,
    },
    /// Reverse the next `batch_len` frames sent to `dst` (simulating out-of-order delivery).
    ReverseNextBatch {
        dst: SocketAddr,
        batch_len: usize,
        buffered: Vec<(Vec<u8>, SocketAddr)>,
    },
}

struct EndpointMailbox {
    queue: Mutex<VecDeque<(Vec<u8>, SocketAddr)>>,
    ready: Condvar,
}

impl EndpointMailbox {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
        }
    }

    fn push(&self, frame: Vec<u8>, src: SocketAddr) {
        let mut q = self.queue.lock().unwrap();
        q.push_back((frame, src));
        self.ready.notify_one();
    }

    fn pop(&self, timeout: Duration) -> Option<(Vec<u8>, SocketAddr)> {
        let mut q = self.queue.lock().unwrap();
        if let Some(item) = q.pop_front() {
            return Some(item);
        }
        if timeout.is_zero() {
            return None;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return q.pop_front();
            }
            let wait = deadline.saturating_duration_since(now);
            let (guard, wait_res) = self.ready.wait_timeout(q, wait).unwrap();
            q = guard;
            if let Some(item) = q.pop_front() {
                return Some(item);
            }
            if wait_res.timed_out() {
                return None;
            }
        }
    }
}

/// Shared in-process switch connecting multiple [`InProcPipeTransport`] endpoints
/// without opening OS sockets.
#[derive(Default)]
pub struct InProcPipeBus {
    endpoints: Mutex<HashMap<SocketAddr, Arc<EndpointMailbox>>>,
    faults: Mutex<Vec<InProcFault>>,
}

impl InProcPipeBus {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Register a new endpoint at `addr` and return its [`InProcPipeTransport`].
    pub fn register(self: &Arc<Self>, addr: SocketAddr) -> Result<InProcPipeTransport, PipelineError> {
        let mut map = self.endpoints.lock().unwrap();
        if map.contains_key(&addr) {
            return Err(PipelineError::Transport(format!(
                "in-proc endpoint {} already registered",
                addr
            )));
        }
        let mailbox = Arc::new(EndpointMailbox::new());
        map.insert(addr, Arc::clone(&mailbox));
        Ok(InProcPipeTransport {
            addr,
            mailbox,
            bus: Arc::clone(self),
        })
    }

    /// Attach a deterministic fault rule (used by reliability & CRC tests).
    pub fn add_fault(&self, fault: InProcFault) {
        self.faults.lock().unwrap().push(fault);
    }

    fn deliver(&self, src: SocketAddr, dst: SocketAddr, frame: &[u8]) -> Result<(), PipelineError> {
        let mailbox = {
            let map = self.endpoints.lock().unwrap();
            map.get(&dst).cloned()
        };
        let Some(mailbox) = mailbox else {
            return Err(PipelineError::Transport(format!(
                "no in-proc endpoint bound at {}",
                dst
            )));
        };

        let mut payload = frame.to_vec();
        let chunk_idx = if payload.len() >= MKPP_HEADER_SIZE {
            Some(u16::from_le_bytes([payload[32], payload[33]]))
        } else {
            None
        };
        let msg_kind_raw = payload.get(5).copied();

        let mut to_deliver: Vec<(Vec<u8>, SocketAddr)> = Vec::new();
        let mut suppressed = false;

        {
            let mut faults = self.faults.lock().unwrap();
            for fault in faults.iter_mut() {
                match fault {
                    InProcFault::DropChunk {
                        dst: fdst,
                        chunk_idx: fidx,
                        remaining,
                    } if *remaining > 0
                        && *fdst == dst
                        && msg_kind_raw == Some(MsgKind::ActivationChunk as u8)
                        && chunk_idx == Some(*fidx) =>
                    {
                        *remaining -= 1;
                        suppressed = true;
                        break;
                    }
                    InProcFault::CorruptChunk {
                        dst: fdst,
                        chunk_idx: fidx,
                        byte_offset,
                        xor_mask,
                        remaining,
                    } if *remaining > 0
                        && *fdst == dst
                        && msg_kind_raw == Some(MsgKind::ActivationChunk as u8)
                        && chunk_idx == Some(*fidx) =>
                    {
                        *remaining -= 1;
                        if *byte_offset < payload.len() {
                            payload[*byte_offset] ^= *xor_mask;
                        }
                        break;
                    }
                    InProcFault::ReverseNextBatch {
                        dst: fdst,
                        batch_len,
                        buffered,
                    } if *batch_len > 0
                        && *fdst == dst
                        && msg_kind_raw == Some(MsgKind::ActivationChunk as u8) =>
                    {
                        buffered.push((payload.clone(), src));
                        suppressed = true;
                        if buffered.len() >= *batch_len {
                            while let Some(item) = buffered.pop() {
                                to_deliver.push(item);
                            }
                            *batch_len = 0;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            faults.retain(|f| match f {
                InProcFault::DropChunk { remaining, .. }
                | InProcFault::CorruptChunk { remaining, .. } => *remaining > 0,
                InProcFault::ReverseNextBatch { batch_len, .. } => *batch_len > 0,
            });
        }

        if !suppressed {
            mailbox.push(payload, src);
        }
        for (pkt, psrc) in to_deliver {
            mailbox.push(pkt, psrc);
        }
        Ok(())
    }
}

/// Zero-socket deterministic in-process transport for unit/integration tests and
/// single-host multi-GPU loopback.
pub struct InProcPipeTransport {
    addr: SocketAddr,
    mailbox: Arc<EndpointMailbox>,
    bus: Arc<InProcPipeBus>,
}

impl PipeTransport for InProcPipeTransport {
    fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    fn send_datagram(&self, dst: SocketAddr, frame: &[u8]) -> Result<(), PipelineError> {
        self.bus.deliver(self.addr, dst, frame)
    }

    fn recv_datagram(
        &self,
        buf: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<(usize, SocketAddr)>, PipelineError> {
        let Some((pkt, src)) = self.mailbox.pop(timeout) else {
            return Ok(None);
        };
        if pkt.len() > buf.len() {
            return Err(PipelineError::BufferTooSmall {
                needed: pkt.len(),
                available: buf.len(),
            });
        }
        buf[..pkt.len()].copy_from_slice(&pkt);
        Ok(Some((pkt.len(), src)))
    }
}

// ---------------------------------------------------------------------------
// Real UDP transport (`UdpPipeTransport`) with optional Linux `SO_BUSY_POLL`
// ---------------------------------------------------------------------------

/// Configuration for [`UdpPipeTransport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpTransportConfig {
    pub bind_addr: SocketAddr,
    /// Optional Linux `SO_BUSY_POLL` spin budget in microseconds (ignored cleanly on non-Linux).
    pub busy_poll_us: Option<u32>,
    /// Optional OS socket receive buffer size hint in bytes.
    pub recv_buf_bytes: Option<usize>,
    /// Optional OS socket send buffer size hint in bytes.
    pub send_buf_bytes: Option<usize>,
}

impl UdpTransportConfig {
    pub fn new(bind_addr: SocketAddr) -> Self {
        Self {
            bind_addr,
            busy_poll_us: Some(50),
            recv_buf_bytes: Some(4 * 1024 * 1024),
            send_buf_bytes: Some(4 * 1024 * 1024),
        }
    }
}

#[cfg(target_os = "linux")]
fn apply_linux_busy_poll(socket: &UdpSocket, busy_poll_us: u32) -> bool {
    use std::os::unix::io::AsRawFd;
    const SOL_SOCKET: i32 = 1;
    const SO_BUSY_POLL: i32 = 46;
    extern "C" {
        fn setsockopt(
            fd: i32,
            level: i32,
            name: i32,
            value: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
    }
    let val: i32 = busy_poll_us.min(i32::MAX as u32) as i32;
    // SAFETY: `socket.as_raw_fd()` is an open UDP socket owned by `socket`, and `&val`
    // points to a valid `i32` for `size_of::<i32>()` bytes.
    let rc = unsafe {
        setsockopt(
            socket.as_raw_fd(),
            SOL_SOCKET,
            SO_BUSY_POLL,
            &val as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        )
    };
    rc == 0
}

#[cfg(not(target_os = "linux"))]
fn apply_linux_busy_poll(_socket: &UdpSocket, _busy_poll_us: u32) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn apply_socket_buf_size(socket: &UdpSocket, opt_name: i32, bytes: usize) {
    use std::os::unix::io::AsRawFd;
    const SOL_SOCKET: i32 = 1;
    extern "C" {
        fn setsockopt(
            fd: i32,
            level: i32,
            name: i32,
            value: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
    }
    let val: i32 = bytes.min(i32::MAX as usize) as i32;
    // SAFETY: `socket.as_raw_fd()` is a live UDP socket owned by `socket`, and `&val`
    // is a valid `i32` for `size_of::<i32>()` bytes. Failure is ignored gracefully.
    let _ = unsafe {
        setsockopt(
            socket.as_raw_fd(),
            SOL_SOCKET,
            opt_name,
            &val as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        )
    };
}

/// Standard IPv4/IPv6 UDP transport for 2.5 GbE pipeline hops.
pub struct UdpPipeTransport {
    socket: UdpSocket,
    local_addr: SocketAddr,
    busy_poll_applied: bool,
    nonblocking: AtomicBool,
    cached_timeout_ns: AtomicU64,
}

impl UdpPipeTransport {
    pub fn bind(config: UdpTransportConfig) -> Result<Self, PipelineError> {
        let socket = UdpSocket::bind(config.bind_addr)?;
        let local_addr = socket.local_addr()?;

        #[cfg(target_os = "linux")]
        {
            const SO_SNDBUF: i32 = 7;
            const SO_RCVBUF: i32 = 8;
            if let Some(sz) = config.recv_buf_bytes {
                apply_socket_buf_size(&socket, SO_RCVBUF, sz);
            }
            if let Some(sz) = config.send_buf_bytes {
                apply_socket_buf_size(&socket, SO_SNDBUF, sz);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config.recv_buf_bytes, config.send_buf_bytes);
        }

        let busy_poll_applied = config
            .busy_poll_us
            .map(|us| apply_linux_busy_poll(&socket, us))
            .unwrap_or(false);

        Ok(Self {
            socket,
            local_addr,
            busy_poll_applied,
            nonblocking: AtomicBool::new(false),
            cached_timeout_ns: AtomicU64::new(0),
        })
    }

    pub fn bind_addr(addr: SocketAddr) -> Result<Self, PipelineError> {
        Self::bind(UdpTransportConfig::new(addr))
    }

    fn set_wait_mode(&self, timeout: Duration) -> Result<(), PipelineError> {
        if timeout.is_zero() {
            if !self.nonblocking.load(Ordering::Relaxed) {
                self.socket.set_nonblocking(true)?;
                self.nonblocking.store(true, Ordering::Relaxed);
            }
            return Ok(());
        }
        if self.nonblocking.load(Ordering::Relaxed) {
            self.socket.set_nonblocking(false)?;
            self.nonblocking.store(false, Ordering::Relaxed);
        }
        let ns = timeout.as_nanos().min(u64::MAX as u128).max(1) as u64;
        if self.cached_timeout_ns.load(Ordering::Relaxed) != ns {
            self.socket.set_read_timeout(Some(timeout))?;
            self.cached_timeout_ns.store(ns, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl PipeTransport for UdpPipeTransport {
    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn send_datagram(&self, dst: SocketAddr, frame: &[u8]) -> Result<(), PipelineError> {
        loop {
            match self.socket.send_to(frame, dst) {
                Ok(n) if n == frame.len() => return Ok(()),
                Ok(n) => {
                    return Err(PipelineError::Transport(format!(
                        "short UDP datagram send to {}: wrote {} of {} bytes",
                        dst,
                        n,
                        frame.len()
                    )));
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(PipelineError::Io(err)),
            }
        }
    }

    fn recv_datagram(
        &self,
        buf: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<(usize, SocketAddr)>, PipelineError> {
        self.set_wait_mode(timeout)?;
        loop {
            match self.socket.recv_from(buf) {
                Ok((n, peer)) => return Ok(Some((n, peer))),
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset
                    ) =>
                {
                    return Ok(None);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(PipelineError::Io(err)),
            }
        }
    }

    fn busy_poll_active(&self) -> bool {
        self.busy_poll_applied
    }
}

// ---------------------------------------------------------------------------
// Reliable chunking + ACK/NACK channel (`PipeChannel<T>`)
// ---------------------------------------------------------------------------

/// Configuration for [`PipeChannel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeChannelConfig {
    /// Maximum payload bytes per datagram (`DEFAULT_MTU_PAYLOAD = 1400`, or `JUMBO_MTU_PAYLOAD = 8900`).
    pub mtu_payload: usize,
    /// When true, `send_message` requests and waits for receiver `Ack` / handles `Nack` retransmits.
    pub reliable_ack: bool,
    /// Maximum wait for an `Ack` before triggering a retry.
    pub ack_timeout: Duration,
    /// Maximum retransmit attempts before surfacing [`PipelineError::Timeout`].
    pub max_retries: u32,
    /// Idle duration on a partial multi-chunk assembly before emitting a targeted `Nack`.
    pub nack_idle_timeout: Duration,
    /// Maximum age of an abandoned partial assembly before eviction.
    pub stale_assembly_timeout: Duration,
}

impl Default for PipeChannelConfig {
    fn default() -> Self {
        Self {
            mtu_payload: DEFAULT_MTU_PAYLOAD,
            reliable_ack: true,
            ack_timeout: Duration::from_millis(120),
            max_retries: 6,
            nack_idle_timeout: Duration::from_millis(2),
            stale_assembly_timeout: Duration::from_secs(5),
        }
    }
}

/// Cumulative transport/protocol counters for a [`PipeChannel`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipeChannelStats {
    pub frames_sent: u64,
    pub frames_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub acks_sent: u64,
    pub acks_received: u64,
    pub nacks_sent: u64,
    pub nacks_received: u64,
    pub retransmits: u64,
    pub crc_errors: u64,
    pub malformed_frames: u64,
    pub duplicate_chunks: u64,
    pub evicted_incomplete: u64,
}

/// Telemetry returned for one completed `send_message` transfer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendReceipt {
    pub bytes_sent: usize,
    pub chunks_sent: u16,
    pub retransmits: u32,
    pub wire_us: u64,
}

/// Fully reassembled and CRC-verified message delivered by [`PipeChannel::recv_message`].
#[derive(Clone, Debug)]
pub struct ReceivedMessage {
    pub header: MkpPipeHeader,
    pub payload: Vec<u8>,
    pub peer_addr: SocketAddr,
}

/// Reliable chunked framing channel built over any [`PipeTransport`].
///
/// Reuses chunk encode buffers and maintains a full-duplex `completed_inbox` so
/// concurrent bidirectional micro-batched traffic never drops frames while
/// awaiting an `Ack`.
pub struct PipeChannel<T: PipeTransport> {
    transport: T,
    config: PipeChannelConfig,
    reassembler: ChunkReassembler,
    rx_buf: Vec<u8>,
    tx_chunks: Vec<Vec<u8>>,
    completed_inbox: VecDeque<ReceivedMessage>,
    stats: PipeChannelStats,
}

impl<T: PipeTransport> PipeChannel<T> {
    pub fn new(transport: T, config: PipeChannelConfig) -> Self {
        let rx_cap = (config.mtu_payload.max(DEFAULT_MTU_PAYLOAD) + MKPP_HEADER_SIZE).max(16_384);
        Self {
            transport,
            config,
            reassembler: ChunkReassembler::default(),
            rx_buf: vec![0u8; rx_cap],
            tx_chunks: Vec::new(),
            completed_inbox: VecDeque::new(),
            stats: PipeChannelStats::default(),
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.transport.local_addr()
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn config(&self) -> PipeChannelConfig {
        self.config
    }

    pub fn set_mtu_payload(&mut self, mtu_payload: usize) {
        if mtu_payload > 0 {
            self.config.mtu_payload = mtu_payload;
            let needed = mtu_payload + MKPP_HEADER_SIZE;
            if self.rx_buf.len() < needed {
                self.rx_buf.resize(needed, 0);
            }
        }
    }

    pub fn stats(&self) -> PipeChannelStats {
        let mut s = self.stats;
        s.duplicate_chunks = self.reassembler.duplicate_chunks;
        s.evicted_incomplete = self.reassembler.evicted_incomplete;
        s
    }

    /// True if an already-assembled message is waiting in the local inbox.
    pub fn has_pending_inbox(&self) -> bool {
        !self.completed_inbox.is_empty()
    }

    /// Send a single small fire-and-forget control datagram (such as a `Heartbeat` reply)
    /// without waiting for an `Ack`.
    pub fn send_control_datagram(
        &mut self,
        dst: SocketAddr,
        mut header: MkpPipeHeader,
        payload: &[u8],
    ) -> Result<(), PipelineError> {
        header.flags &= !FLAG_ACK_REQUESTED;
        header.chunk_idx = 0;
        header.chunk_count = 1;
        let frame = encode_frame(&header, payload)?;
        self.transport.send_datagram(dst, &frame)?;
        self.stats.frames_sent += 1;
        self.stats.bytes_sent += frame.len() as u64;
        Ok(())
    }

    /// Encode `payload` into reusable chunk buffers without per-hop heap churn.
    fn prepare_tx_chunks(
        &mut self,
        template: &MkpPipeHeader,
        payload: &[u8],
    ) -> Result<u16, PipelineError> {
        let mtu = self.config.mtu_payload.max(1);
        let chunk_count_usize = if payload.is_empty() {
            1
        } else {
            payload.len().div_ceil(mtu)
        };
        let chunk_count = u16::try_from(chunk_count_usize).map_err(|_| {
            PipelineError::InvalidPayload(format!(
                "payload {} bytes at mtu {} exceeds u16::MAX chunks",
                payload.len(),
                mtu
            ))
        })?;

        if self.tx_chunks.len() < chunk_count_usize {
            self.tx_chunks.resize_with(chunk_count_usize, Vec::new);
        }

        if payload.is_empty() {
            let mut hdr = *template;
            hdr.chunk_idx = 0;
            hdr.chunk_count = 1;
            let buf = &mut self.tx_chunks[0];
            buf.resize(MKPP_HEADER_SIZE, 0);
            let n = encode_frame_into(&hdr, &[], buf)?;
            buf.truncate(n);
            return Ok(1);
        }

        for (idx, slice) in payload.chunks(mtu).enumerate() {
            let mut hdr = *template;
            hdr.chunk_idx = idx as u16;
            hdr.chunk_count = chunk_count;
            let frame_len = MKPP_HEADER_SIZE + slice.len();
            let buf = &mut self.tx_chunks[idx];
            if buf.len() < frame_len {
                buf.resize(frame_len, 0);
            }
            let n = encode_frame_into(&hdr, slice, buf)?;
            buf.truncate(n);
        }

        Ok(chunk_count)
    }

    fn send_ack_for(&mut self, hdr: &MkpPipeHeader, peer: SocketAddr) -> Result<(), PipelineError> {
        let mut ack = MkpPipeHeader::new(
            MsgKind::Ack,
            hdr.dtype,
            0,
            hdr.session_id,
            hdr.step_id,
            hdr.micro_batch_id,
            hdr.stage_idx,
            hdr.seq_pos,
            hdr.seq_len,
            hdr.hidden_dim,
        );
        ack.chunk_idx = 0;
        ack.chunk_count = 0;
        let mut buf = [0u8; MKPP_HEADER_SIZE];
        let n = encode_frame_into(&ack, &[], &mut buf)?;
        self.transport.send_datagram(peer, &buf[..n])?;
        self.stats.acks_sent += 1;
        self.stats.frames_sent += 1;
        self.stats.bytes_sent += n as u64;
        Ok(())
    }

    fn flush_stalled_nacks(&mut self, now: Instant) -> Result<(), PipelineError> {
        let stalled = self
            .reassembler
            .collect_stalled_nacks(now, self.config.nack_idle_timeout);
        for (hdr, peer, missing) in stalled {
            let mut nack_hdr = MkpPipeHeader::new(
                MsgKind::Nack,
                hdr.dtype,
                0,
                hdr.session_id,
                hdr.step_id,
                hdr.micro_batch_id,
                hdr.stage_idx,
                hdr.seq_pos,
                hdr.seq_len,
                hdr.hidden_dim,
            );
            nack_hdr.chunk_idx = missing.first().copied().unwrap_or(0);
            nack_hdr.chunk_count = hdr.chunk_count;
            let payload = encode_nack_payload(&missing);
            let frame = encode_frame(&nack_hdr, &payload)?;
            self.transport.send_datagram(peer, &frame)?;
            self.stats.nacks_sent += 1;
            self.stats.frames_sent += 1;
            self.stats.bytes_sent += frame.len() as u64;
        }
        Ok(())
    }

    fn handle_inbound_frame(
        &mut self,
        header: MkpPipeHeader,
        payload: &[u8],
        peer: SocketAddr,
        now: Instant,
    ) -> Result<(), PipelineError> {
        match header.msg_kind {
            MsgKind::ActivationChunk => {
                match self.reassembler.push_chunk(header, payload, peer, now)? {
                    ReassembleOutcome::Incomplete { .. } => {}
                    ReassembleOutcome::Complete {
                        header: full_hdr,
                        payload: assembled,
                    } => {
                        if full_hdr.ack_requested() {
                            self.send_ack_for(&full_hdr, peer)?;
                        }
                        self.completed_inbox.push_back(ReceivedMessage {
                            header: full_hdr,
                            payload: assembled,
                            peer_addr: peer,
                        });
                    }
                    ReassembleOutcome::Duplicate { already_completed } => {
                        if already_completed && header.ack_requested() {
                            // Previous ACK may have been lost; re-ACK so sender clears cleanly.
                            self.send_ack_for(&header, peer)?;
                        }
                    }
                }
            }
            MsgKind::ResetSession | MsgKind::Heartbeat | MsgKind::StageConfig => {
                if header.ack_requested() {
                    self.send_ack_for(&header, peer)?;
                }
                self.completed_inbox.push_back(ReceivedMessage {
                    header,
                    payload: payload.to_vec(),
                    peer_addr: peer,
                });
            }
            MsgKind::Ack => {
                self.stats.acks_received += 1;
            }
            MsgKind::Nack => {
                self.stats.nacks_received += 1;
            }
        }
        Ok(())
    }

    /// Send a logical message (chunked at `mtu_payload`) to `dst`, performing
    /// bounded ACK/NACK retransmission when `reliable_ack` is enabled.
    pub fn send_message(
        &mut self,
        dst: SocketAddr,
        mut template: MkpPipeHeader,
        payload: &[u8],
    ) -> Result<SendReceipt, PipelineError> {
        let start = Instant::now();
        if self.config.reliable_ack {
            template.flags |= FLAG_ACK_REQUESTED;
        } else {
            template.flags &= !FLAG_ACK_REQUESTED;
        }

        let chunk_count = self.prepare_tx_chunks(&template, payload)?;
        let mut total_bytes_sent = 0usize;
        for idx in 0..(chunk_count as usize) {
            let frame = &self.tx_chunks[idx];
            self.transport.send_datagram(dst, frame)?;
            total_bytes_sent += frame.len();
            self.stats.frames_sent += 1;
            self.stats.bytes_sent += frame.len() as u64;
        }

        if !self.config.reliable_ack {
            return Ok(SendReceipt {
                bytes_sent: total_bytes_sent,
                chunks_sent: chunk_count,
                retransmits: 0,
                wire_us: start.elapsed().as_micros() as u64,
            });
        }

        let expected_key = MessageKey {
            session_id: template.session_id,
            step_id: template.step_id,
            micro_batch_id: template.micro_batch_id,
            stage_idx: template.stage_idx,
            msg_kind: template.msg_kind,
        };
        let mut retransmits = 0u32;

        for attempt in 0..=self.config.max_retries {
            let mut deadline = Instant::now() + self.config.ack_timeout;
            loop {
                let now = Instant::now();
                let _ = self.flush_stalled_nacks(now);
                if now >= deadline {
                    break;
                }
                let wait = deadline
                    .saturating_duration_since(now)
                    .min(self.config.nack_idle_timeout.max(Duration::from_millis(1)));

                let Some((n, peer)) = self.transport.recv_datagram(&mut self.rx_buf, wait)? else {
                    continue;
                };
                self.stats.frames_received += 1;
                self.stats.bytes_received += n as u64;

                let (in_hdr, in_payload_len) = match decode_frame(&self.rx_buf[..n]) {
                    Ok((hdr, pl)) => (hdr, pl.len()),
                    Err(PipelineError::CrcMismatch { .. }) => {
                        self.stats.crc_errors += 1;
                        continue;
                    }
                    Err(_) => {
                        self.stats.malformed_frames += 1;
                        continue;
                    }
                };
                let matches_expected = in_hdr.session_id == expected_key.session_id
                    && in_hdr.step_id == expected_key.step_id
                    && in_hdr.micro_batch_id == expected_key.micro_batch_id
                    && in_hdr.stage_idx == expected_key.stage_idx;

                if in_hdr.msg_kind == MsgKind::Ack && matches_expected {
                    self.stats.acks_received += 1;
                    return Ok(SendReceipt {
                        bytes_sent: total_bytes_sent,
                        chunks_sent: chunk_count,
                        retransmits,
                        wire_us: start.elapsed().as_micros() as u64,
                    });
                }

                if in_hdr.msg_kind == MsgKind::Nack && matches_expected {
                    self.stats.nacks_received += 1;
                    let missing = decode_nack_payload(
                        &self.rx_buf[MKPP_HEADER_SIZE..MKPP_HEADER_SIZE + in_payload_len],
                    )
                    .unwrap_or_default();
                    if missing.is_empty() {
                        for idx in 0..(chunk_count as usize) {
                            let frame = &self.tx_chunks[idx];
                            self.transport.send_datagram(dst, frame)?;
                            total_bytes_sent += frame.len();
                            self.stats.frames_sent += 1;
                            self.stats.bytes_sent += frame.len() as u64;
                        }
                    } else {
                        for idx in missing {
                            if (idx as usize) < chunk_count as usize {
                                let frame = &self.tx_chunks[idx as usize];
                                self.transport.send_datagram(dst, frame)?;
                                total_bytes_sent += frame.len();
                                self.stats.frames_sent += 1;
                                self.stats.bytes_sent += frame.len() as u64;
                            }
                        }
                    }
                    retransmits += 1;
                    self.stats.retransmits += 1;
                    deadline = Instant::now() + self.config.ack_timeout;
                    continue;
                }

                // Unrelated inbound frame arrived while waiting for ACK: reassemble and stash
                // so full-duplex micro-batch traffic never loses a frame.
                let payload_copy =
                    self.rx_buf[MKPP_HEADER_SIZE..MKPP_HEADER_SIZE + in_payload_len].to_vec();
                self.handle_inbound_frame(in_hdr, &payload_copy, peer, Instant::now())?;
            }

            if attempt < self.config.max_retries {
                retransmits += 1;
                self.stats.retransmits += 1;
                for idx in 0..(chunk_count as usize) {
                    let frame = &self.tx_chunks[idx];
                    self.transport.send_datagram(dst, frame)?;
                    total_bytes_sent += frame.len();
                    self.stats.frames_sent += 1;
                    self.stats.bytes_sent += frame.len() as u64;
                }
            }
        }

        Err(PipelineError::Timeout {
            stage_idx: template.stage_idx,
            step_id: template.step_id,
            micro_batch_id: template.micro_batch_id,
        })
    }

    /// Receive the next fully reassembled, CRC-verified message, waiting up to `timeout`.
    /// Drains any messages stashed during full-duplex sends first.
    pub fn recv_message(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<ReceivedMessage>, PipelineError> {
        if let Some(msg) = self.completed_inbox.pop_front() {
            return Ok(Some(msg));
        }

        let deadline = Instant::now() + timeout;
        let mut polled_once = false;
        loop {
            let now = Instant::now();
            self.flush_stalled_nacks(now)?;
            self.reassembler
                .evict_stale(now, self.config.stale_assembly_timeout);

            let wait = if timeout.is_zero() {
                if polled_once {
                    return Ok(None);
                }
                polled_once = true;
                Duration::ZERO
            } else {
                if now >= deadline {
                    return Ok(None);
                }
                deadline
                    .saturating_duration_since(now)
                    .min(self.config.nack_idle_timeout.max(Duration::from_millis(1)))
            };

            let Some((n, peer)) = self.transport.recv_datagram(&mut self.rx_buf, wait)? else {
                if timeout.is_zero() || Instant::now() >= deadline {
                    return Ok(None);
                }
                continue;
            };
            self.stats.frames_received += 1;
            self.stats.bytes_received += n as u64;

            let (header, payload_len) = match decode_frame(&self.rx_buf[..n]) {
                Ok((hdr, pl)) => (hdr, pl.len()),
                Err(PipelineError::CrcMismatch { .. }) => {
                    self.stats.crc_errors += 1;
                    continue;
                }
                Err(_) => {
                    self.stats.malformed_frames += 1;
                    continue;
                }
            };
            let payload_copy =
                self.rx_buf[MKPP_HEADER_SIZE..MKPP_HEADER_SIZE + payload_len].to_vec();
            self.handle_inbound_frame(header, &payload_copy, peer, Instant::now())?;
            if let Some(msg) = self.completed_inbox.pop_front() {
                return Ok(Some(msg));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::fp8::ActivationDtype;
    use crate::pipeline::protocol::fp8_group_size_to_flag_bits;
    use std::net::{IpAddr, Ipv4Addr};
    use std::thread;

    fn addr(octet: u8, port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, octet)), port)
    }

    #[test]
    fn inproc_channel_recovers_from_dropped_chunk_via_targeted_nack() {
        let bus = InProcPipeBus::new();
        let tx_addr = addr(1, 9200);
        let rx_addr = addr(2, 9201);
        let tx_t = bus.register(tx_addr).unwrap();
        let rx_t = bus.register(rx_addr).unwrap();

        // Drop chunk 2 of a 5-chunk d=6144 FP8 payload once.
        bus.add_fault(InProcFault::DropChunk {
            dst: rx_addr,
            chunk_idx: 2,
            remaining: 1,
        });

        let payload: Vec<u8> = (0..6240usize)
            .map(|i| ((i * 53 + 7) & 0xff) as u8)
            .collect();
        let expected = payload.clone();

        let rx_cfg = PipeChannelConfig {
            mtu_payload: DEFAULT_MTU_PAYLOAD,
            reliable_ack: true,
            ack_timeout: Duration::from_millis(80),
            max_retries: 5,
            nack_idle_timeout: Duration::from_millis(3),
            stale_assembly_timeout: Duration::from_secs(2),
        };
        let tx_cfg = rx_cfg;

        let rx_thread = thread::spawn(move || {
            let mut ch = PipeChannel::new(rx_t, rx_cfg);
            let msg = ch
                .recv_message(Duration::from_secs(2))
                .unwrap()
                .expect("receiver should assemble message after NACK retransmit");
            (msg.payload, ch.stats())
        });

        let mut tx_ch = PipeChannel::new(tx_t, tx_cfg);
        let hdr = MkpPipeHeader::new(
            MsgKind::ActivationChunk,
            ActivationDtype::Fp8E4M3,
            fp8_group_size_to_flag_bits(128),
            10,
            1,
            0,
            1,
            0,
            1,
            6144,
        );
        let receipt = tx_ch.send_message(rx_addr, hdr, &payload).unwrap();
        assert_eq!(receipt.chunks_sent, 5);
        assert!(
            receipt.retransmits >= 1,
            "expected at least one retransmit after drop"
        );

        let (got, rx_stats) = rx_thread.join().unwrap();
        assert_eq!(got, expected);
        assert!(rx_stats.nacks_sent >= 1, "expected receiver to emit targeted NACK");
        assert!(tx_ch.stats().nacks_received >= 1, "expected sender to handle targeted NACK");
    }

    #[test]
    fn inproc_channel_rejects_crc_corruption_and_recovers_via_nack() {
        let bus = InProcPipeBus::new();
        let tx_addr = addr(3, 9202);
        let rx_addr = addr(4, 9203);
        let tx_t = bus.register(tx_addr).unwrap();
        let rx_t = bus.register(rx_addr).unwrap();

        // Corrupt a payload byte inside chunk 1 once.
        bus.add_fault(InProcFault::CorruptChunk {
            dst: rx_addr,
            chunk_idx: 1,
            byte_offset: MKPP_HEADER_SIZE + 25,
            xor_mask: 0x40,
            remaining: 1,
        });

        let payload: Vec<u8> = (0..6240usize)
            .map(|i| ((i * 29 + 3) & 0xff) as u8)
            .collect();
        let expected = payload.clone();

        let cfg = PipeChannelConfig {
            mtu_payload: DEFAULT_MTU_PAYLOAD,
            reliable_ack: true,
            ack_timeout: Duration::from_millis(80),
            max_retries: 5,
            nack_idle_timeout: Duration::from_millis(3),
            stale_assembly_timeout: Duration::from_secs(2),
        };

        let rx_thread = thread::spawn(move || {
            let mut ch = PipeChannel::new(rx_t, cfg);
            let msg = ch
                .recv_message(Duration::from_secs(2))
                .unwrap()
                .expect("receiver should recover after CRC rejection");
            (msg.payload, ch.stats())
        });

        let mut tx_ch = PipeChannel::new(tx_t, cfg);
        let hdr = MkpPipeHeader::new(
            MsgKind::ActivationChunk,
            ActivationDtype::Fp8E4M3,
            fp8_group_size_to_flag_bits(128),
            11,
            2,
            0,
            1,
            0,
            1,
            6144,
        );
        let receipt = tx_ch.send_message(rx_addr, hdr, &payload).unwrap();
        assert!(receipt.retransmits >= 1);

        let (got, rx_stats) = rx_thread.join().unwrap();
        assert_eq!(got, expected);
        assert_eq!(rx_stats.crc_errors, 1);
        assert!(rx_stats.nacks_sent >= 1);
    }

    #[test]
    fn inproc_channel_handles_reversed_chunk_order_with_zero_retransmits() {
        let bus = InProcPipeBus::new();
        let tx_addr = addr(5, 9204);
        let rx_addr = addr(6, 9205);
        let tx_t = bus.register(tx_addr).unwrap();
        let rx_t = bus.register(rx_addr).unwrap();

        bus.add_fault(InProcFault::ReverseNextBatch {
            dst: rx_addr,
            batch_len: 5,
            buffered: Vec::new(),
        });

        let payload: Vec<u8> = (0..6240usize).map(|i| (i & 0xff) as u8).collect();
        let expected = payload.clone();
        let cfg = PipeChannelConfig {
            ack_timeout: Duration::from_millis(500),
            ..PipeChannelConfig::default()
        };
        let ready = Arc::new(std::sync::Barrier::new(2));
        let rx_ready = Arc::clone(&ready);

        let rx_thread = thread::spawn(move || {
            let mut ch = PipeChannel::new(rx_t, cfg);
            rx_ready.wait();
            ch.recv_message(Duration::from_secs(2))
                .unwrap()
                .unwrap()
                .payload
        });

        let mut tx_ch = PipeChannel::new(tx_t, cfg);
        ready.wait();
        let hdr = MkpPipeHeader::new(
            MsgKind::ActivationChunk,
            ActivationDtype::Fp8E4M3,
            fp8_group_size_to_flag_bits(128),
            12,
            1,
            0,
            1,
            0,
            1,
            6144,
        );
        let receipt = tx_ch.send_message(rx_addr, hdr, &payload).unwrap();
        assert_eq!(receipt.retransmits, 0);
        assert_eq!(rx_thread.join().unwrap(), expected);
    }

    #[test]
    fn udp_transport_chunked_roundtrip_on_localhost() {
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let tx_t = UdpPipeTransport::bind_addr(loopback).unwrap();
        let rx_t = UdpPipeTransport::bind_addr(loopback).unwrap();
        let rx_addr = rx_t.local_addr();

        let payload: Vec<u8> = (0..6240usize)
            .map(|i| ((i * 17 + 11) & 0xff) as u8)
            .collect();
        let expected = payload.clone();
        let cfg = PipeChannelConfig::default();

        let rx_thread = thread::spawn(move || {
            let mut ch = PipeChannel::new(rx_t, cfg);
            ch.recv_message(Duration::from_secs(2))
                .unwrap()
                .expect("UDP receiver timed out")
                .payload
        });

        let mut tx_ch = PipeChannel::new(tx_t, cfg);
        let hdr = MkpPipeHeader::new(
            MsgKind::ActivationChunk,
            ActivationDtype::Fp8E4M3,
            fp8_group_size_to_flag_bits(128),
            99,
            1,
            0,
            1,
            0,
            1,
            6144,
        );
        let receipt = tx_ch.send_message(rx_addr, hdr, &payload).unwrap();
        assert_eq!(receipt.chunks_sent, 5);
        assert_eq!(rx_thread.join().unwrap(), expected);
    }
}

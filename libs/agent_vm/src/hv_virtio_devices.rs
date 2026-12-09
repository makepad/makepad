// ---- console ----

pub const VIRTIO_ID_BLOCK: u32 = 2;
pub const VIRTIO_ID_CONSOLE: u32 = 3;
pub const VIRTIO_ID_VSOCK: u32 = 19;
pub const VIRTIO_ID_FS: u32 = 26;

/// Guest output a console or a vsock connection holds for the host before
/// the device stops taking more from the guest (the guest's writes then
/// wait; nothing is dropped).
const HOST_BUFFER: usize = 256 * 1024;

/// A virtio console: the guest's `hvc0`, for boot logs and an emergency
/// shell. Queue 0 carries host-to-guest bytes, queue 1 guest-to-host.
#[derive(Default)]
pub struct VirtioConsoleDevice {
    input: VecDeque<u8>,
    output: Vec<u8>,
}

impl VirtioConsoleDevice {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes for the guest to read. The VMM polls the device afterwards.
    pub fn push_input(&mut self, data: &[u8]) {
        self.input.extend(data);
    }

    /// What the guest wrote since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.output)
    }
}

impl VirtioDevice for VirtioConsoleDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // cols, rows (u16 each), max_nr_ports, emerg_wr (u32 each).
        let mut config = [0u8; 12];
        config[0..2].copy_from_slice(&80u16.to_le_bytes());
        config[2..4].copy_from_slice(&24u16.to_le_bytes());
        config[4..8].copy_from_slice(&1u32.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError> {
        let mut used = false;
        let (rx, tx) = queues.split_at_mut(1);
        let (rx, tx) = (&mut rx[0], &mut tx[0]);
        while self.output.len() < HOST_BUFFER {
            let Some(chain) = tx.pop(mem)? else { break };
            let mut reader = ChainReader::new(&chain.readable);
            let mut buf = [0u8; 1024];
            loop {
                let n = reader.read(mem, &mut buf)?;
                if n == 0 {
                    break;
                }
                self.output.extend_from_slice(&buf[..n]);
            }
            tx.push_used(mem, chain.head, 0)?;
            used = true;
        }
        while !self.input.is_empty() {
            let Some(chain) = rx.pop(mem)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            while writer.remaining() > 0 && !self.input.is_empty() {
                let (front, _) = self.input.as_slices();
                let n = writer.write(mem, front)?;
                self.input.drain(..n);
            }
            rx.push_used(mem, chain.head, writer.written())?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.input.clear();
    }
}

// ---- block ----

/// What a block device stores its sectors in.
pub trait BlockBackend {
    /// The size in bytes.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fills `buf` from `offset`; `false` on an I/O error.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool;
    /// Stores `data` at `offset`; `false` on an I/O error.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool;
    fn flush(&mut self) -> bool {
        true
    }
}

/// A block device held in memory (an image loaded whole).
pub struct MemBlock(pub Vec<u8>);

impl BlockBackend for MemBlock {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        let range = usize::try_from(offset).ok().and_then(|start| Some(start..start.checked_add(buf.len())?));
        match range.and_then(|range| self.0.get(range)) {
            Some(bytes) => {
                buf.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        let range = usize::try_from(offset).ok().and_then(|start| Some(start..start.checked_add(data.len())?));
        match range.and_then(|range| self.0.get_mut(range)) {
            Some(bytes) => {
                bytes.copy_from_slice(data);
                true
            }
            None => false,
        }
    }
}

const BLK_T_IN: u32 = 0;
const BLK_T_OUT: u32 = 1;
const BLK_T_FLUSH: u32 = 4;
const BLK_T_GET_ID: u32 = 8;
const BLK_S_OK: u8 = 0;
const BLK_S_IOERR: u8 = 1;
const BLK_S_UNSUPP: u8 = 2;
const BLK_F_RO: u64 = 1 << 5;
const BLK_F_FLUSH: u64 = 1 << 9;
const SECTOR: u64 = 512;

/// A virtio block device: the guest's root file system image, read-only by
/// default.
pub struct VirtioBlkDevice {
    backend: Box<dyn BlockBackend>,
    read_only: bool,
}

impl VirtioBlkDevice {
    pub fn new(backend: Box<dyn BlockBackend>, read_only: bool) -> Self {
        Self { backend, read_only }
    }

    /// Serves one request; the bytes written into the chain.
    fn request(&mut self, chain: &DescChain, mem: &mut dyn GuestMem) -> Result<u32, QueueError> {
        let mut reader = ChainReader::new(&chain.readable);
        let mut writer = ChainWriter::new(&chain.writable);
        let Some(data_room) = writer.remaining().checked_sub(1) else {
            // No room for the status byte: nothing can be answered.
            return Ok(0);
        };
        let mut header = [0u8; 16];
        let header_ok = reader.read(mem, &mut header)? == header.len();
        let kind = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let sector = u64::from_le_bytes([
            header[8], header[9], header[10], header[11], header[12], header[13], header[14], header[15],
        ]);
        let mut buf = vec![0u8; 64 * 1024];
        // Whether `len` bytes from `sector` lie inside the device.
        let in_range = |backend: &dyn BlockBackend, len: u64| {
            len % SECTOR == 0
                && sector.checked_mul(SECTOR).and_then(|start| start.checked_add(len)).is_some_and(|end| end <= backend.len())
        };
        let status = if !header_ok {
            BLK_S_IOERR
        } else {
            match kind {
                BLK_T_IN if in_range(self.backend.as_ref(), data_room) => {
                    let mut offset = sector * SECTOR;
                    let mut left = data_room;
                    let mut ok = true;
                    while left > 0 && ok {
                        let n = left.min(buf.len() as u64) as usize;
                        ok = self.backend.read_at(offset, &mut buf[..n]);
                        if ok {
                            writer.write(mem, &buf[..n])?;
                            offset += n as u64;
                            left -= n as u64;
                        }
                    }
                    if ok { BLK_S_OK } else { BLK_S_IOERR }
                }
                BLK_T_OUT if !self.read_only && in_range(self.backend.as_ref(), reader.remaining()) => {
                    let mut offset = sector * SECTOR;
                    let mut ok = true;
                    loop {
                        let n = reader.read(mem, &mut buf)?;
                        if n == 0 || !ok {
                            break;
                        }
                        ok = self.backend.write_at(offset, &buf[..n]);
                        offset += n as u64;
                    }
                    if ok { BLK_S_OK } else { BLK_S_IOERR }
                }
                BLK_T_IN | BLK_T_OUT => BLK_S_IOERR,
                BLK_T_FLUSH => {
                    if self.backend.flush() { BLK_S_OK } else { BLK_S_IOERR }
                }
                BLK_T_GET_ID => {
                    let mut id = [0u8; 20];
                    let name = b"makepad-agent-vm";
                    id[..name.len()].copy_from_slice(name);
                    writer.write(mem, &id[..(data_room.min(20)) as usize])?;
                    BLK_S_OK
                }
                _ => BLK_S_UNSUPP,
            }
        };
        // The status byte is the last byte of the chain's writable part.
        let skip = writer.remaining() - 1;
        let zeros = [0u8; 512];
        let mut left = skip;
        while left > 0 {
            let n = left.min(zeros.len() as u64) as usize;
            writer.write(mem, &zeros[..n])?;
            left -= n as u64;
        }
        writer.write(mem, &[status])?;
        Ok(writer.written())
    }
}

impl VirtioDevice for VirtioBlkDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn features(&self) -> u64 {
        BLK_F_FLUSH | if self.read_only { BLK_F_RO } else { 0 }
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // The capacity in 512-byte sectors.
        config_bytes(&(self.backend.len() / SECTOR).to_le_bytes(), offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError> {
        let mut used = false;
        while let Some(chain) = queues[0].pop(mem)? {
            let written = self.request(&chain, mem)?;
            queues[0].push_used(mem, chain.head, written)?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {}
}

// ---- vsock ----

/// The context id of the host, on every vsock.
pub const VSOCK_CID_HOST: u64 = 2;
const VSOCK_HEADER: usize = 44;
const VSOCK_TYPE_STREAM: u16 = 1;
const VSOCK_OP_REQUEST: u16 = 1;
const VSOCK_OP_RESPONSE: u16 = 2;
const VSOCK_OP_RST: u16 = 3;
const VSOCK_OP_SHUTDOWN: u16 = 4;
const VSOCK_OP_RW: u16 = 5;
const VSOCK_OP_CREDIT_UPDATE: u16 = 6;
const VSOCK_OP_CREDIT_REQUEST: u16 = 7;
/// The largest payload of one packet in either direction.
const VSOCK_MAX_PAYLOAD: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct VsockHeader {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    len: u32,
    kind: u16,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
}

impl VsockHeader {
    fn decode(b: &[u8; VSOCK_HEADER]) -> Self {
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

    fn encode(&self) -> [u8; VSOCK_HEADER] {
        let mut b = [0u8; VSOCK_HEADER];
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    /// Bytes the host has read from `inbound`, ever (what the guest's credit
    /// is counted against).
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
    /// Bytes the guest still has room for.
    fn peer_credit(&self) -> u32 {
        self.peer_buf_alloc.saturating_sub(self.tx_cnt.wrapping_sub(self.peer_fwd_cnt))
    }
}

/// A virtio socket device: the one channel between the guest init and the
/// host supervisor. The guest connects to a port the host listens on; the
/// host then reads and writes the stream with [`recv`](Self::recv) and
/// [`send`](Self::send) and feeds the bytes to the protocol's frame decoder.
///
/// Queue 0 carries host-to-guest packets, queue 1 guest-to-host, queue 2
/// (events) is unused.
pub struct VirtioVsockDevice {
    guest_cid: u64,
    listening: Vec<u32>,
    conns: Vec<VsockConn>,
    accepted: VecDeque<VsockConnId>,
    /// Replies that carry no data (RESPONSE, RST, CREDIT_UPDATE).
    replies: VecDeque<VsockHeader>,
}

impl VirtioVsockDevice {
    /// A device for the guest with context id `guest_cid` (3 or above).
    pub fn new(guest_cid: u64) -> Self {
        Self { guest_cid, listening: Vec::new(), conns: Vec::new(), accepted: VecDeque::new(), replies: VecDeque::new() }
    }

    /// Lets the guest connect to `port` on the host.
    pub fn listen(&mut self, port: u32) {
        if !self.listening.contains(&port) {
            self.listening.push(port);
        }
    }

    /// The next stream the guest opened.
    pub fn accept(&mut self) -> Option<VsockConnId> {
        self.accepted.pop_front()
    }

    fn conn_mut(&mut self, id: VsockConnId) -> Option<&mut VsockConn> {
        self.conns.iter_mut().find(|conn| conn.id == id)
    }

    /// Whether the stream is open, or closed by the guest with bytes still
    /// to read.
    pub fn is_open(&self, id: VsockConnId) -> bool {
        self.conns.iter().any(|conn| conn.id == id && (!conn.peer_closed || !conn.inbound.is_empty()))
    }

    /// Takes up to `max` bytes the guest sent on `id`.
    pub fn recv(&mut self, id: VsockConnId, max: usize) -> Vec<u8> {
        let Some(conn) = self.conn_mut(id) else {
            return Vec::new();
        };
        let take = max.min(conn.inbound.len());
        let data: Vec<u8> = conn.inbound.drain(..take).collect();
        conn.fwd_cnt = conn.fwd_cnt.wrapping_add(take as u32);
        conn.credit_stale |= take > 0;
        data
    }

    /// Queues bytes for the guest on `id`. They leave as the guest's credit
    /// and buffers allow; the VMM polls the device afterwards.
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
            self.replies.push_back(self.reply(&conn.id, VSOCK_OP_RST, conn.fwd_cnt));
        }
    }

    fn reply(&self, id: &VsockConnId, op: u16, fwd_cnt: u32) -> VsockHeader {
        VsockHeader {
            src_cid: VSOCK_CID_HOST,
            dst_cid: self.guest_cid,
            src_port: id.host_port,
            dst_port: id.guest_port,
            len: 0,
            kind: VSOCK_TYPE_STREAM,
            op,
            flags: 0,
            buf_alloc: HOST_BUFFER as u32,
            fwd_cnt,
        }
    }

    /// One packet from the guest.
    fn guest_packet(&mut self, header: VsockHeader, payload: &[u8]) {
        if header.src_cid != self.guest_cid || header.dst_cid != VSOCK_CID_HOST {
            return;
        }
        let id = VsockConnId { guest_port: header.src_port, host_port: header.dst_port };
        if header.kind != VSOCK_TYPE_STREAM {
            self.replies.push_back(self.reply(&id, VSOCK_OP_RST, 0));
            return;
        }
        let known = self.conns.iter().position(|conn| conn.id == id);
        if let Some(index) = known {
            let conn = &mut self.conns[index];
            conn.peer_buf_alloc = header.buf_alloc;
            conn.peer_fwd_cnt = header.fwd_cnt;
        }
        match (header.op, known) {
            (VSOCK_OP_REQUEST, None) if self.listening.contains(&id.host_port) => {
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
                self.replies.push_back(self.reply(&id, VSOCK_OP_RESPONSE, 0));
            }
            (VSOCK_OP_RW, Some(index)) => {
                let conn = &mut self.conns[index];
                // The guest was told how much room there is; sending past it
                // breaks the stream rather than growing the buffer.
                if conn.peer_closed || conn.inbound.len() + payload.len() > HOST_BUFFER {
                    let conn = self.conns.remove(index);
                    self.replies.push_back(self.reply(&id, VSOCK_OP_RST, conn.fwd_cnt));
                } else {
                    conn.inbound.extend(payload);
                }
            }
            (VSOCK_OP_SHUTDOWN, Some(index)) => {
                let conn = &mut self.conns[index];
                conn.peer_closed = true;
                conn.outbound.clear();
                let fwd_cnt = conn.fwd_cnt;
                self.replies.push_back(self.reply(&id, VSOCK_OP_RST, fwd_cnt));
            }
            (VSOCK_OP_RST, Some(index)) => {
                self.conns[index].peer_closed = true;
                self.conns[index].outbound.clear();
            }
            (VSOCK_OP_CREDIT_REQUEST, Some(index)) => self.conns[index].credit_stale = true,
            (VSOCK_OP_CREDIT_UPDATE, Some(_)) | (VSOCK_OP_RST, None) => {}
            // Anything else has no stream to belong to.
            _ => self.replies.push_back(self.reply(&id, VSOCK_OP_RST, 0)),
        }
    }

    /// The next packet for the guest that fits `room` bytes of payload.
    fn next_for_guest(&mut self, room: usize) -> Option<(VsockHeader, Vec<u8>)> {
        if let Some(header) = self.replies.pop_front() {
            return Some((header, Vec::new()));
        }
        // Streams the guest closed and the host has emptied are forgotten.
        self.conns.retain(|conn| !conn.peer_closed || !conn.inbound.is_empty());
        if let Some(index) = self.conns.iter().position(|conn| conn.credit_stale) {
            self.conns[index].credit_stale = false;
            let (id, fwd_cnt) = (self.conns[index].id, self.conns[index].fwd_cnt);
            return Some((self.reply(&id, VSOCK_OP_CREDIT_UPDATE, fwd_cnt), Vec::new()));
        }
        let index = self.conns.iter().position(|conn| !conn.outbound.is_empty() && conn.peer_credit() > 0)?;
        let take = room.min(VSOCK_MAX_PAYLOAD).min(self.conns[index].peer_credit() as usize).min(self.conns[index].outbound.len());
        if take == 0 {
            return None;
        }
        let conn = &mut self.conns[index];
        let payload: Vec<u8> = conn.outbound.drain(..take).collect();
        conn.tx_cnt = conn.tx_cnt.wrapping_add(take as u32);
        let (id, fwd_cnt) = (conn.id, conn.fwd_cnt);
        let mut header = self.reply(&id, VSOCK_OP_RW, fwd_cnt);
        header.len = take as u32;
        Some((header, payload))
    }

    fn has_for_guest(&self) -> bool {
        !self.replies.is_empty()
            || self.conns.iter().any(|conn| conn.credit_stale || (!conn.outbound.is_empty() && conn.peer_credit() > 0))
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

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError> {
        let mut used = false;
        // Guest to host.
        while let Some(chain) = queues[1].pop(mem)? {
            let mut reader = ChainReader::new(&chain.readable);
            let mut raw = [0u8; VSOCK_HEADER];
            if reader.read(mem, &mut raw)? == VSOCK_HEADER {
                let header = VsockHeader::decode(&raw);
                // A packet that claims more than it carries, or more than a
                // packet may, is dropped whole.
                let len = header.len as usize;
                if len <= VSOCK_MAX_PAYLOAD && len as u64 <= reader.remaining() {
                    let mut payload = vec![0u8; len];
                    reader.read(mem, &mut payload)?;
                    self.guest_packet(header, &payload);
                }
            }
            queues[1].push_used(mem, chain.head, 0)?;
            used = true;
        }
        // Host to guest: a buffer is taken only when there is a packet.
        while self.has_for_guest() {
            let Some(chain) = queues[0].pop(mem)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            let room = (writer.remaining() as usize).saturating_sub(VSOCK_HEADER);
            if writer.remaining() >= VSOCK_HEADER as u64 {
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

// ---- file system stub ----

const FUSE_IN_HEADER: usize = 40;
const ENOSYS: i32 = 38;

/// The place of the virtio-fs device, without a file system behind it yet.
///
/// The guest finds a device with the workspace tag, so its mount is a clean
/// "not implemented" instead of a hang: every FUSE request is answered with
/// `ENOSYS`. Serving the scoped workspace through it is the hypervisor
/// lane's work; on macOS the framework's own virtio-fs does it.
pub struct VirtioFsStub {
    tag: [u8; 36],
    /// Requests answered so far.
    pub refused: u64,
}

impl VirtioFsStub {
    /// A stub with mount tag `tag` (cut at 36 bytes).
    pub fn new(tag: &str) -> Self {
        let mut bytes = [0u8; 36];
        let len = tag.len().min(36);
        bytes[..len].copy_from_slice(&tag.as_bytes()[..len]);
        Self { tag: bytes, refused: 0 }
    }
}

impl VirtioDevice for VirtioFsStub {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_FS
    }

    fn features(&self) -> u64 {
        0
    }

    /// The high-priority queue and one request queue.
    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // The tag, then the number of request queues.
        let mut config = [0u8; 40];
        config[..36].copy_from_slice(&self.tag);
        config[36..40].copy_from_slice(&1u32.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut dyn GuestMem) -> Result<bool, QueueError> {
        let mut used = false;
        for queue in queues.iter_mut() {
            while let Some(chain) = queue.pop(mem)? {
                let mut request = [0u8; FUSE_IN_HEADER];
                let complete = ChainReader::new(&chain.readable).read(mem, &mut request)? == FUSE_IN_HEADER;
                let mut writer = ChainWriter::new(&chain.writable);
                // fuse_out_header: len, error, unique. Requests without a
                // reply buffer (FORGET) get none.
                if complete && writer.remaining() >= 16 {
                    let mut reply = [0u8; 16];
                    reply[0..4].copy_from_slice(&16u32.to_le_bytes());
                    reply[4..8].copy_from_slice(&(-ENOSYS).to_le_bytes());
                    reply[8..16].copy_from_slice(&request[8..16]);
                    writer.write(mem, &reply)?;
                }
                queue.push_used(mem, chain.head, writer.written())?;
                self.refused += 1;
                used = true;
            }
        }
        Ok(used)
    }

    fn reset(&mut self) {}
}

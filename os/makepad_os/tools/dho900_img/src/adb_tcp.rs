//! Pure-Rust Android Debug Bridge (ADB) client over TCP (`:55555` on stock Rigol DHO800/DHO900).
//!
//! Implements the binary ADB transport (`CNXN`, `OPEN`, `OKAY`, `WRTE`, `CLSE`), `shell:`,
//! `root:`, and the 8-bit clean `sync:` (`SEND`/`RECV`) protocol with zero external crates and
//! zero external `adb` binary.

use std::{
    collections::VecDeque,
    fmt,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    thread,
    time::Duration,
};

const A_CNXN: u32 = 0x4E58_4E43;
const A_AUTH: u32 = 0x4854_5541;
const A_OPEN: u32 = 0x4E45_504F;
const A_OKAY: u32 = 0x5941_4B4F;
const A_CLSE: u32 = 0x4553_4C43;
const A_WRTE: u32 = 0x4554_5257;

const ADB_VERSION_24: u32 = 0x0100_0000;
const ADB_VERSION_SKIP_CHECKSUM: u32 = 0x0100_0001;
const DEFAULT_MAXDATA: u32 = 256 * 1024;
const MAX_PACKET_DATA: usize = 4 * 1024 * 1024;
const SYNC_DATA_MAX: usize = 64 * 1024;
const DEFAULT_ROOT_RECONNECT_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum AdbError {
    Io(io::Error),
    AuthRequired(String),
    Protocol(String),
    SyncFailed(String),
    NotRoot(String),
}

impl fmt::Display for AdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "ADB I/O error: {e}"),
            Self::AuthRequired(msg) => write!(f, "ADB authentication required: {msg}"),
            Self::Protocol(msg) => write!(f, "ADB protocol error: {msg}"),
            Self::SyncFailed(msg) => write!(f, "ADB sync failed: {msg}"),
            Self::NotRoot(msg) => write!(f, "ADB root unavailable: {msg}"),
        }
    }
}

impl std::error::Error for AdbError {}

impl From<io::Error> for AdbError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

#[derive(Clone, Copy, Debug)]
struct AdbHeader {
    command: u32,
    arg0: u32,
    arg1: u32,
    data_length: u32,
    data_crc32: u32,
    magic: u32,
}

impl AdbHeader {
    fn encode(&self) -> [u8; 24] {
        let mut buf = [0u8; 24];
        buf[0..4].copy_from_slice(&self.command.to_le_bytes());
        buf[4..8].copy_from_slice(&self.arg0.to_le_bytes());
        buf[8..12].copy_from_slice(&self.arg1.to_le_bytes());
        buf[12..16].copy_from_slice(&self.data_length.to_le_bytes());
        buf[16..20].copy_from_slice(&self.data_crc32.to_le_bytes());
        buf[20..24].copy_from_slice(&self.magic.to_le_bytes());
        buf
    }

    fn decode(buf: &[u8; 24]) -> Self {
        let word = |off| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        Self {
            command: word(0),
            arg0: word(4),
            arg1: word(8),
            data_length: word(12),
            data_crc32: word(16),
            magic: word(20),
        }
    }
}

/// ADB wire payload checksum: 32-bit wrapping byte sum (not IEEE CRC-32).
pub(crate) fn adb_checksum(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |acc, &b| acc.wrapping_add(u32::from(b)))
}

pub struct AdbClient {
    stream: TcpStream,
    addr: SocketAddr,
    timeout: Duration,
    next_local_id: u32,
    maxdata: usize,
    peer_version: u32,
    banner: String,
}

impl AdbClient {
    pub fn connect(addr: SocketAddr, timeout: Duration) -> core::result::Result<Self, AdbError> {
        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let _ = stream.set_nodelay(true);
        let mut client = Self {
            stream,
            addr,
            timeout,
            next_local_id: 1,
            maxdata: 4096,
            peer_version: ADB_VERSION_24,
            banner: String::new(),
        };
        client.send_packet(A_CNXN, ADB_VERSION_24, DEFAULT_MAXDATA, b"host::dho900-img\0")?;
        let (hdr, data) = client.recv_packet()?;
        match hdr.command {
            A_CNXN => {
                client.peer_version = hdr.arg0;
                client.maxdata = (hdr.arg1 as usize).clamp(4096, DEFAULT_MAXDATA as usize);
                let banner = data.strip_suffix(&[0]).unwrap_or(&data);
                client.banner = String::from_utf8_lossy(banner).into_owned();
                Ok(client)
            }
            A_AUTH => Err(AdbError::AuthRequired(
                "remote adbd requested RSA AUTH; verify the target is a stock Rigol DHO800/DHO900 on port 55555 or authorize this host first".into(),
            )),
            other => Err(AdbError::Protocol(format!("expected CNXN reply, got {other:#010x}"))),
        }
    }

    pub fn banner(&self) -> &str {
        &self.banner
    }

    pub fn ensure_root(&mut self) -> core::result::Result<(), AdbError> {
        self.ensure_root_with_delay(DEFAULT_ROOT_RECONNECT_WAIT)
    }

    fn probe_uid(&mut self) -> core::result::Result<String, AdbError> {
        let uid = self.shell("id -u")?;
        let trimmed = uid.trim();
        let numeric = !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit());
        if is_root_uid_output(trimmed) || numeric {
            return Ok(uid);
        }
        self.shell("id")
    }

    pub(crate) fn ensure_root_with_delay(&mut self, wait: Duration) -> core::result::Result<(), AdbError> {
        if is_root_uid_output(&self.probe_uid()?) {
            return Ok(());
        }
        let (local_id, remote_id) = self.open_stream("root:")?;
        let mut reply = Vec::new();
        loop {
            let (hdr, data) = match self.recv_packet() {
                Ok(pkt) => pkt,
                Err(e) if is_disconnect_io(&e) => break,
                Err(e) => return Err(e),
            };
            if hdr.arg1 != local_id {
                continue;
            }
            match hdr.command {
                A_WRTE if hdr.arg0 == remote_id => {
                    reply.extend_from_slice(&data);
                    match self.send_packet(A_OKAY, local_id, remote_id, &[]) {
                        Ok(()) => {}
                        Err(e) if is_disconnect_io(&e) => break,
                        Err(e) => return Err(e),
                    }
                }
                A_CLSE => {
                    let _ = self.send_packet(A_CLSE, local_id, remote_id, &[]);
                    break;
                }
                _ => {}
            }
        }
        let note = String::from_utf8_lossy(&reply);
        if note.to_ascii_lowercase().contains("already running as root")
            && self.probe_uid().is_ok_and(|u| is_root_uid_output(&u))
        {
            return Ok(());
        }
        thread::sleep(wait);
        let mut last_err: Option<AdbError> = None;
        let mut last_uid: Option<String> = None;
        for attempt in 0..20 {
            match Self::connect(self.addr, self.timeout) {
                Ok(mut reconnected) => match reconnected.probe_uid() {
                    Ok(uid) if is_root_uid_output(&uid) => {
                        *self = reconnected;
                        return Ok(());
                    }
                    Ok(uid) => {
                        last_uid = Some(uid);
                        last_err = None;
                    }
                    Err(e) if is_disconnect_io(&e) => {
                        last_err = Some(e);
                    }
                    Err(e) => return Err(e),
                },
                Err(e) => {
                    last_err = Some(e);
                }
            }
            if attempt < 19 {
                thread::sleep(Duration::from_millis(250));
            }
        }
        if let Some(uid) = last_uid {
            return Err(AdbError::NotRoot(format!(
                "expected uid 0 after root:, got {:?} (root reply: {:?})",
                uid.trim(),
                note.trim()
            )));
        }
        Err(last_err.unwrap_or_else(|| {
            AdbError::NotRoot(format!("root reconnect failed (root reply: {:?})", note.trim()))
        }))
    }

    pub fn shell(&mut self, cmd: &str) -> core::result::Result<String, AdbError> {
        if cmd.contains('\0') {
            return Err(AdbError::Protocol("shell command contains NUL".into()));
        }
        let (local_id, remote_id) = self.open_stream(&format!("shell:{cmd}"))?;
        let mut out = Vec::new();
        loop {
            let (hdr, data) = self.recv_packet()?;
            if hdr.arg1 != local_id {
                continue;
            }
            match hdr.command {
                A_WRTE if hdr.arg0 == remote_id => {
                    out.extend_from_slice(&data);
                    self.send_packet(A_OKAY, local_id, remote_id, &[])?;
                }
                A_CLSE => {
                    let _ = self.send_packet(A_CLSE, local_id, remote_id, &[]);
                    break;
                }
                A_OKAY => {}
                other => {
                    return Err(AdbError::Protocol(format!(
                        "unexpected packet {other:#010x} during shell stream"
                    )));
                }
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    pub fn sync_send(&mut self, local_bytes: &[u8], remote_path: &str, mode: u32) -> core::result::Result<(), AdbError> {
        if remote_path.is_empty() || remote_path.contains('\0') || remote_path.contains(',') {
            return Err(AdbError::Protocol(format!("invalid remote sync path {remote_path:?}")));
        }
        let (local_id, remote_id) = self.open_stream("sync:")?;
        let mut reader = SyncReader::new(local_id, remote_id);
        let result = (|| -> core::result::Result<(), AdbError> {
            let spec = format!("{remote_path},{mode}");
            let mut req = Vec::with_capacity(8 + spec.len());
            req.extend_from_slice(b"SEND");
            req.extend_from_slice(&(spec.len() as u32).to_le_bytes());
            req.extend_from_slice(spec.as_bytes());
            self.send_stream_bytes(local_id, remote_id, &req, &mut reader)?;

            let mut chunk_hdr = [0u8; 8];
            chunk_hdr[..4].copy_from_slice(b"DATA");
            for chunk in local_bytes.chunks(SYNC_DATA_MAX) {
                chunk_hdr[4..8].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
                let mut frame = Vec::with_capacity(8 + chunk.len());
                frame.extend_from_slice(&chunk_hdr);
                frame.extend_from_slice(chunk);
                self.send_stream_bytes(local_id, remote_id, &frame, &mut reader)?;
            }

            let mut done = [0u8; 8];
            done[..4].copy_from_slice(b"DONE");
            done[4..8].copy_from_slice(&0u32.to_le_bytes());
            self.send_stream_bytes(local_id, remote_id, &done, &mut reader)?;

            let mut reply = [0u8; 8];
            reader.read_exact(self, &mut reply)?;
            match &reply[..4] {
                b"OKAY" => Ok(()),
                b"FAIL" => {
                    let msg_len = u32::from_le_bytes(reply[4..8].try_into().unwrap()) as usize;
                    let mut msg = vec![0u8; msg_len.min(4096)];
                    if !msg.is_empty() {
                        reader.read_exact(self, &mut msg)?;
                    }
                    Err(AdbError::SyncFailed(String::from_utf8_lossy(&msg).into_owned()))
                }
                other => Err(AdbError::Protocol(format!("unexpected sync SEND reply {other:?}"))),
            }
        })();
        let _ = self.close_stream(local_id, remote_id, reader.closed);
        result
    }

    pub fn sync_recv(&mut self, remote_path: &str) -> core::result::Result<Vec<u8>, AdbError> {
        if remote_path.is_empty() || remote_path.contains('\0') {
            return Err(AdbError::Protocol(format!("invalid remote sync path {remote_path:?}")));
        }
        let (local_id, remote_id) = self.open_stream("sync:")?;
        let mut reader = SyncReader::new(local_id, remote_id);
        let result = (|| -> core::result::Result<Vec<u8>, AdbError> {
            let mut req = Vec::with_capacity(8 + remote_path.len());
            req.extend_from_slice(b"RECV");
            req.extend_from_slice(&(remote_path.len() as u32).to_le_bytes());
            req.extend_from_slice(remote_path.as_bytes());
            self.send_stream_bytes(local_id, remote_id, &req, &mut reader)?;

            let mut out = Vec::new();
            let mut hdr = [0u8; 8];
            loop {
                reader.read_exact(self, &mut hdr)?;
                let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
                match &hdr[..4] {
                    b"DATA" => {
                        if len > MAX_PACKET_DATA {
                            return Err(AdbError::Protocol(format!("oversized sync DATA chunk ({len})")));
                        }
                        let start = out.len();
                        out.resize(start + len, 0);
                        reader.read_exact(self, &mut out[start..])?;
                    }
                    b"DONE" => break,
                    b"FAIL" => {
                        let mut msg = vec![0u8; len.min(4096)];
                        if !msg.is_empty() {
                            reader.read_exact(self, &mut msg)?;
                        }
                        return Err(AdbError::SyncFailed(String::from_utf8_lossy(&msg).into_owned()));
                    }
                    other => {
                        return Err(AdbError::Protocol(format!("unexpected sync RECV tag {other:?}")));
                    }
                }
            }
            Ok(out)
        })();
        let _ = self.close_stream(local_id, remote_id, reader.closed);
        result
    }

    fn alloc_local_id(&mut self) -> u32 {
        let id = self.next_local_id;
        self.next_local_id = self.next_local_id.wrapping_add(1).max(1);
        id
    }

    fn open_stream(&mut self, dest: &str) -> core::result::Result<(u32, u32), AdbError> {
        let local_id = self.alloc_local_id();
        let mut payload = Vec::with_capacity(dest.len() + 1);
        payload.extend_from_slice(dest.as_bytes());
        payload.push(0);
        self.send_packet(A_OPEN, local_id, 0, &payload)?;
        loop {
            let (hdr, _) = self.recv_packet()?;
            if hdr.arg1 != local_id {
                continue;
            }
            match hdr.command {
                A_OKAY if hdr.arg0 != 0 => return Ok((local_id, hdr.arg0)),
                A_CLSE => return Err(AdbError::Protocol(format!("remote refused stream {dest:?}"))),
                other => {
                    return Err(AdbError::Protocol(format!(
                        "unexpected packet {other:#010x} waiting for OPEN OKAY on {dest:?}"
                    )));
                }
            }
        }
    }

    fn send_stream_bytes(
        &mut self,
        local_id: u32,
        remote_id: u32,
        data: &[u8],
        reader: &mut SyncReader,
    ) -> core::result::Result<(), AdbError> {
        for chunk in data.chunks(self.maxdata) {
            self.send_packet(A_WRTE, local_id, remote_id, chunk)?;
            loop {
                let (hdr, incoming) = self.recv_packet()?;
                if hdr.arg1 != local_id {
                    continue;
                }
                match hdr.command {
                    A_OKAY if hdr.arg0 == remote_id => break,
                    A_WRTE if hdr.arg0 == remote_id => {
                        reader.buf.extend(incoming);
                        self.send_packet(A_OKAY, local_id, remote_id, &[])?;
                    }
                    A_CLSE => {
                        reader.closed = true;
                        return Err(AdbError::Protocol("remote closed sync stream mid-write".into()));
                    }
                    other => {
                        return Err(AdbError::Protocol(format!(
                            "unexpected packet {other:#010x} waiting for WRTE OKAY"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn close_stream(&mut self, local_id: u32, remote_id: u32, already_closed: bool) -> core::result::Result<(), AdbError> {
        if !already_closed {
            self.send_packet(A_CLSE, local_id, remote_id, &[])?;
        }
        Ok(())
    }

    fn send_packet(&mut self, command: u32, arg0: u32, arg1: u32, data: &[u8]) -> core::result::Result<(), AdbError> {
        let len = u32::try_from(data.len()).map_err(|_| AdbError::Protocol("packet payload exceeds u32".into()))?;
        let hdr = AdbHeader {
            command,
            arg0,
            arg1,
            data_length: len,
            data_crc32: adb_checksum(data),
            magic: command ^ 0xFFFF_FFFF,
        };
        self.stream.write_all(&hdr.encode())?;
        if !data.is_empty() {
            self.stream.write_all(data)?;
        }
        self.stream.flush()?;
        Ok(())
    }

    fn recv_packet(&mut self) -> core::result::Result<(AdbHeader, Vec<u8>), AdbError> {
        let mut raw = [0u8; 24];
        self.stream.read_exact(&mut raw)?;
        let hdr = AdbHeader::decode(&raw);
        if hdr.magic != (hdr.command ^ 0xFFFF_FFFF) {
            return Err(AdbError::Protocol(format!(
                "invalid ADB magic {:#010x} for command {:#010x}",
                hdr.magic, hdr.command
            )));
        }
        let len = hdr.data_length as usize;
        if len > MAX_PACKET_DATA {
            return Err(AdbError::Protocol(format!("oversized ADB packet ({len} bytes)")));
        }
        let mut data = vec![0u8; len];
        if len > 0 {
            self.stream.read_exact(&mut data)?;
        }
        let verify_sum = self.peer_version < ADB_VERSION_SKIP_CHECKSUM || hdr.data_crc32 != 0;
        if verify_sum && hdr.data_crc32 != adb_checksum(&data) {
            return Err(AdbError::Protocol(format!(
                "ADB payload checksum mismatch (expected {:#010x}, got {:#010x})",
                hdr.data_crc32,
                adb_checksum(&data)
            )));
        }
        Ok((hdr, data))
    }
}

struct SyncReader {
    local_id: u32,
    remote_id: u32,
    buf: VecDeque<u8>,
    closed: bool,
}

impl SyncReader {
    fn new(local_id: u32, remote_id: u32) -> Self {
        Self { local_id, remote_id, buf: VecDeque::new(), closed: false }
    }

    fn read_exact(&mut self, client: &mut AdbClient, mut dst: &mut [u8]) -> core::result::Result<(), AdbError> {
        while !dst.is_empty() {
            if !self.buf.is_empty() {
                let take = dst.len().min(self.buf.len());
                for slot in &mut dst[..take] {
                    *slot = self.buf.pop_front().unwrap();
                }
                dst = &mut dst[take..];
                continue;
            }
            if self.closed {
                return Err(AdbError::Protocol("unexpected EOF on sync stream".into()));
            }
            let (hdr, data) = client.recv_packet()?;
            if hdr.arg1 != self.local_id {
                continue;
            }
            match hdr.command {
                A_WRTE if hdr.arg0 == self.remote_id => {
                    self.buf.extend(data);
                    client.send_packet(A_OKAY, self.local_id, self.remote_id, &[])?;
                }
                A_CLSE => {
                    self.closed = true;
                    let _ = client.send_packet(A_CLSE, self.local_id, self.remote_id, &[]);
                }
                A_OKAY => {}
                other => {
                    return Err(AdbError::Protocol(format!(
                        "unexpected packet {other:#010x} reading sync stream"
                    )));
                }
            }
        }
        Ok(())
    }
}

fn is_disconnect_io(err: &AdbError) -> bool {
    matches!(
        err,
        AdbError::Io(e)
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
            )
    )
}

fn is_root_uid_output(out: &str) -> bool {
    let t = out.trim();
    t == "0" || t.starts_with("uid=0(") || t.contains("uid=0(")
}

#[cfg(test)]
pub(crate) mod test_server {
    use super::*;
    use std::{
        collections::BTreeMap,
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    pub struct MockAdbState {
        pub require_auth: bool,
        pub is_root: bool,
        pub drop_after_root_wrte: bool,
        pub custom_id_u: bool,
        pub root_reply: Option<String>,
        pub files: BTreeMap<String, Vec<u8>>,
        pub file_modes: BTreeMap<String, u32>,
        pub shell_handler: Option<Box<dyn Fn(&mut MockAdbState, &str) -> String + Send>>,
    }

    impl Default for MockAdbState {
        fn default() -> Self {
            Self {
                require_auth: false,
                is_root: true,
                drop_after_root_wrte: false,
                custom_id_u: false,
                root_reply: None,
                files: BTreeMap::new(),
                file_modes: BTreeMap::new(),
                shell_handler: None,
            }
        }
    }

    pub struct MockAdbServer {
        pub addr: SocketAddr,
        pub state: Arc<Mutex<MockAdbState>>,
        _thread: thread::JoinHandle<()>,
    }

    fn write_pkt(stream: &mut TcpStream, cmd: u32, arg0: u32, arg1: u32, data: &[u8]) -> io::Result<()> {
        let hdr = AdbHeader {
            command: cmd,
            arg0,
            arg1,
            data_length: data.len() as u32,
            data_crc32: adb_checksum(data),
            magic: cmd ^ 0xFFFF_FFFF,
        };
        stream.write_all(&hdr.encode())?;
        if !data.is_empty() {
            stream.write_all(data)?;
        }
        stream.flush()
    }

    fn read_pkt(stream: &mut TcpStream) -> io::Result<(AdbHeader, Vec<u8>)> {
        let mut raw = [0u8; 24];
        stream.read_exact(&mut raw)?;
        let hdr = AdbHeader::decode(&raw);
        assert_eq!(hdr.magic, hdr.command ^ 0xFFFF_FFFF);
        let mut data = vec![0u8; hdr.data_length as usize];
        if !data.is_empty() {
            stream.read_exact(&mut data)?;
        }
        assert_eq!(hdr.data_crc32, adb_checksum(&data));
        Ok((hdr, data))
    }

    fn send_wrte_chunks(stream: &mut TcpStream, remote_id: u32, local_id: u32, payload: &[u8], maxdata: usize) -> io::Result<()> {
        for chunk in payload.chunks(maxdata.max(1)) {
            write_pkt(stream, A_WRTE, remote_id, local_id, chunk)?;
            let (ack, _) = read_pkt(stream)?;
            assert_eq!(ack.command, A_OKAY);
            assert_eq!(ack.arg0, local_id);
            assert_eq!(ack.arg1, remote_id);
        }
        Ok(())
    }

    fn handle_sync(
        stream: &mut TcpStream,
        remote_id: u32,
        local_id: u32,
        maxdata: usize,
        state: &Arc<Mutex<MockAdbState>>,
    ) -> io::Result<()> {
        let mut buf: VecDeque<u8> = VecDeque::new();
        let read_exact = |stream: &mut TcpStream, buf: &mut VecDeque<u8>, n: usize| -> io::Result<Option<Vec<u8>>> {
            while buf.len() < n {
                let (hdr, data) = read_pkt(stream)?;
                match hdr.command {
                    A_WRTE if hdr.arg0 == local_id && hdr.arg1 == remote_id => {
                        buf.extend(data);
                        write_pkt(stream, A_OKAY, remote_id, local_id, &[])?;
                    }
                    A_CLSE => return Ok(None),
                    other => panic!("unexpected sync server packet {other:#010x}"),
                }
            }
            Ok(Some((0..n).map(|_| buf.pop_front().unwrap()).collect()))
        };

        let Some(req_hdr) = read_exact(stream, &mut buf, 8)? else { return Ok(()) };
        let len = u32::from_le_bytes(req_hdr[4..8].try_into().unwrap()) as usize;
        let Some(spec_bytes) = read_exact(stream, &mut buf, len)? else { return Ok(()) };
        let spec = String::from_utf8_lossy(&spec_bytes).into_owned();
        match &req_hdr[..4] {
            b"SEND" => {
                let (path, mode_str) = spec.rsplit_once(',').expect("SEND path,mode");
                let mode: u32 = mode_str.parse().expect("decimal mode");
                let mut payload = Vec::new();
                loop {
                    let Some(h) = read_exact(stream, &mut buf, 8)? else { return Ok(()) };
                    let n = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
                    match &h[..4] {
                        b"DATA" => {
                            let Some(chunk) = read_exact(stream, &mut buf, n)? else { return Ok(()) };
                            payload.extend_from_slice(&chunk);
                        }
                        b"DONE" => break,
                        other => panic!("unexpected sync SEND chunk {other:?}"),
                    }
                }
                {
                    let mut st = state.lock().unwrap();
                    st.files.insert(path.to_owned(), payload);
                    st.file_modes.insert(path.to_owned(), mode);
                }
                send_wrte_chunks(stream, remote_id, local_id, b"OKAY\0\0\0\0", maxdata)?;
            }
            b"RECV" => {
                let maybe = state.lock().unwrap().files.get(&spec).cloned();
                match maybe {
                    Some(data) => {
                        let mut reply = Vec::new();
                        for chunk in data.chunks(SYNC_DATA_MAX) {
                            reply.extend_from_slice(b"DATA");
                            reply.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
                            reply.extend_from_slice(chunk);
                        }
                        reply.extend_from_slice(b"DONE\0\0\0\0");
                        send_wrte_chunks(stream, remote_id, local_id, &reply, maxdata)?;
                    }
                    None => {
                        let msg = format!("no such file: {spec}");
                        let mut reply = Vec::with_capacity(8 + msg.len());
                        reply.extend_from_slice(b"FAIL");
                        reply.extend_from_slice(&(msg.len() as u32).to_le_bytes());
                        reply.extend_from_slice(msg.as_bytes());
                        send_wrte_chunks(stream, remote_id, local_id, &reply, maxdata)?;
                    }
                }
            }
            other => panic!("unexpected sync op {other:?}"),
        }
        // Drain client CLSE cleanly.
        let _ = read_pkt(stream);
        Ok(())
    }

    fn handle_conn(mut stream: TcpStream, state: Arc<Mutex<MockAdbState>>) {
        let Ok((hdr, _)) = read_pkt(&mut stream) else { return };
        if hdr.command != A_CNXN {
            return;
        }
        let maxdata = (hdr.arg1 as usize).clamp(4096, 32 * 1024);
        if state.lock().unwrap().require_auth {
            let _ = write_pkt(&mut stream, A_AUTH, 1, 0, &[0x42; 20]);
            return;
        }
        if write_pkt(&mut stream, A_CNXN, ADB_VERSION_24, maxdata as u32, b"device::dho924s\0").is_err() {
            return;
        }
        let mut next_remote = 100u32;
        while let Ok((hdr, data)) = read_pkt(&mut stream) {
            if hdr.command != A_OPEN {
                continue;
            }
            let local_id = hdr.arg0;
            let remote_id = next_remote;
            next_remote += 1;
            let dest = String::from_utf8_lossy(data.strip_suffix(&[0]).unwrap_or(&data)).into_owned();
            if write_pkt(&mut stream, A_OKAY, remote_id, local_id, &[]).is_err() {
                break;
            }
            if dest == "sync:" {
                if handle_sync(&mut stream, remote_id, local_id, maxdata, &state).is_err() {
                    break;
                }
            } else if dest == "root:" {
                let (drop_now, msg) = {
                    let mut st = state.lock().unwrap();
                    st.is_root = true;
                    (
                        st.drop_after_root_wrte,
                        st.root_reply
                            .clone()
                            .unwrap_or_else(|| "restarting adbd as root\n".to_owned()),
                    )
                };
                if drop_now {
                    let _ = write_pkt(&mut stream, A_WRTE, remote_id, local_id, msg.as_bytes());
                    break;
                }
                let _ = send_wrte_chunks(&mut stream, remote_id, local_id, msg.as_bytes(), maxdata);
                let _ = write_pkt(&mut stream, A_CLSE, remote_id, local_id, &[]);
                if !msg.to_ascii_lowercase().contains("already running as root") {
                    break;
                }
            } else if let Some(cmd) = dest.strip_prefix("shell:") {
                let output = {
                    let mut st = state.lock().unwrap();
                    if cmd.trim() == "id -u" && !st.custom_id_u {
                        if st.is_root { "0\n".to_owned() } else { "2000\n".to_owned() }
                    } else if let Some(handler) = st.shell_handler.take() {
                        let out = handler(&mut st, cmd);
                        st.shell_handler = Some(handler);
                        out
                    } else {
                        String::new()
                    }
                };
                if !output.is_empty()
                    && send_wrte_chunks(&mut stream, remote_id, local_id, output.as_bytes(), maxdata).is_err()
                {
                    break;
                }
                if write_pkt(&mut stream, A_CLSE, remote_id, local_id, &[]).is_err() {
                    break;
                }
                let _ = read_pkt(&mut stream);
            } else {
                let _ = write_pkt(&mut stream, A_CLSE, remote_id, local_id, &[]);
            }
        }
    }

    impl MockAdbServer {
        pub fn start(state: MockAdbState) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ADB loopback");
            let addr = listener.local_addr().unwrap();
            let state = Arc::new(Mutex::new(state));
            let shared = Arc::clone(&state);
            let handle = thread::spawn(move || {
                for conn in listener.incoming().flatten() {
                    let st = Arc::clone(&shared);
                    thread::spawn(move || handle_conn(conn, st));
                }
            });
            Self { addr, state, _thread: handle }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_server::{MockAdbServer, MockAdbState};

    #[test]
    fn cnxn_shell_and_binary_sync_roundtrip_preserves_cr_lf_bytes() {
        let mut st = MockAdbState::default();
        st.is_root = false;
        st.shell_handler = Some(Box::new(|_, cmd| format!("echo:{cmd}\n")));
        let server = MockAdbServer::start(st);

        let mut client = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
        assert_eq!(client.banner(), "device::dho924s");
        client.ensure_root_with_delay(Duration::from_millis(20)).unwrap();
        assert_eq!(client.shell("id -u").unwrap().trim(), "0");
        assert_eq!(client.shell("uname -m").unwrap(), "echo:uname -m\n");

        // 256 KiB containing every byte value 0x00..=0xFF including \r, \n, \0, spanning multiple sync DATA chunks.
        let payload: Vec<u8> = (0..(256 * 1024))
            .map(|i| match i % 5 {
                0 => b'\n',
                1 => b'\r',
                2 => 0,
                _ => (i as u8).wrapping_mul(17).wrapping_add((i >> 8) as u8),
            })
            .collect();
        client.sync_send(&payload, "/data/local/tmp/.mkp_test.bin", 0o100600).unwrap();
        assert_eq!(
            server.state.lock().unwrap().file_modes.get("/data/local/tmp/.mkp_test.bin"),
            Some(&0o100600)
        );
        let back = client.sync_recv("/data/local/tmp/.mkp_test.bin").unwrap();
        assert_eq!(back, payload, "8-bit clean binary sync must preserve every byte including CR/LF/NUL");

        assert!(matches!(client.sync_recv("/nonexistent"), Err(AdbError::SyncFailed(_))));

        // AUTH-required daemon must abort immediately instead of hanging.
        let auth_server = MockAdbServer::start(MockAdbState { require_auth: true, ..Default::default() });
        assert!(matches!(
            AdbClient::connect(auth_server.addr, Duration::from_secs(5)),
            Err(AdbError::AuthRequired(_))
        ));
    }

    #[test]
    fn adb_ensure_root_survives_abrupt_eof_and_parses_toolbox_id() {
        // 1. Abrupt TCP drop right after A_WRTE("restarting adbd as root\n"), without A_CLSE.
        let mut st = MockAdbState {
            is_root: false,
            drop_after_root_wrte: true,
            ..Default::default()
        };
        st.shell_handler = None;
        let server = MockAdbServer::start(st);
        let mut client = AdbClient::connect(server.addr, Duration::from_secs(5)).unwrap();
        client.ensure_root_with_delay(Duration::from_millis(20)).unwrap();
        assert_eq!(client.shell("id -u").unwrap().trim(), "0");

        // 2. Legacy toolbox `id` output (`uid=0(root) gid=0(root)`) when `id -u` is unsupported.
        let mut st2 = MockAdbState { is_root: true, custom_id_u: true, ..Default::default() };
        st2.shell_handler = Some(Box::new(|_, cmd| match cmd.trim() {
            "id -u" => "id: invalid option -- u\n".to_owned(),
            "id" => "uid=0(root) gid=0(root) groups=0(root)\n".to_owned(),
            _ => String::new(),
        }));
        let server2 = MockAdbServer::start(st2);
        let mut client2 = AdbClient::connect(server2.addr, Duration::from_secs(5)).unwrap();
        client2.ensure_root_with_delay(Duration::from_millis(20)).unwrap();

        // 3. "adbd is already running as root" reply without closing the connection.
        let mut st3 = MockAdbState {
            is_root: false,
            root_reply: Some("adbd is already running as root\n".to_owned()),
            ..Default::default()
        };
        st3.shell_handler = Some(Box::new(|st, cmd| {
            if cmd.trim() == "id -u" {
                if st.is_root { "0\n".to_owned() } else { "2000\n".to_owned() }
            } else {
                String::new()
            }
        }));
        let server3 = MockAdbServer::start(st3);
        let mut client3 = AdbClient::connect(server3.addr, Duration::from_secs(5)).unwrap();
        client3.ensure_root_with_delay(Duration::from_secs(5)).unwrap();
    }
}

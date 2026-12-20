//! The guest's way to the host's AI services: a Unix socket
//! ([`AIOS_SOCKET`]) whose every client gets its own upstream stream, in the
//! VM to vsock port [`PORT_AIOS`].
//!
//! Both ways carry frames of a 4-byte little-endian length and that many
//! bytes, 1 to [`MAX_AIOS_FRAME_BYTES`]. The relay checks the length and
//! passes the bytes on unread: the host's gate judges what they say. A length
//! out of range ends the connection before any of that frame goes on. A frame
//! is copied through one fixed buffer, so a connection never holds more than
//! [`CHUNK`] bytes each way, and a side that stops reading stops the other.
//!
//! Either side closing closes both. At most [`MAX_AIOS_CLIENTS`] clients are
//! served at once; one more is answered `busy` and closed.

use crate::remote_proxy::HostStream;
use crate::sys::{wait_ready, POLLIN};
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Where the guest's AI programs connect.
pub const AIOS_SOCKET: &str = "/run/makepad-aios.sock";
/// The host's vsock port (`os/vmm`'s `PORT_AIOS`).
pub const PORT_AIOS: u32 = 5004;
/// The longest frame body, either way (`os/vmm`'s `MAX_AIOS_FRAME_BYTES`).
pub const MAX_AIOS_FRAME_BYTES: usize = 256 * 1024;
/// Clients served at once (the host gate's `MAX_AIOS_WORKERS`).
pub const MAX_AIOS_CLIENTS: usize = 8;

/// The bytes of one frame held at a time.
const CHUNK: usize = 16 * 1024;
/// What a client past [`MAX_AIOS_CLIENTS`] is told, in the gate's reply form.
const BUSY: &str = r#"{"req_id":null,"err":"too many AI connections are open","code":"busy"}"#;

/// Opens the upstream stream of one client.
pub trait UpstreamConnector: Send + Sync {
    fn connect(&self) -> io::Result<HostStream>;
}

impl<F: Fn() -> io::Result<HostStream> + Send + Sync> UpstreamConnector for F {
    fn connect(&self) -> io::Result<HostStream> {
        self()
    }
}

/// `AF_VSOCK` to the host's port [`PORT_AIOS`].
#[cfg(target_os = "linux")]
pub struct VsockUpstream;

#[cfg(target_os = "linux")]
impl UpstreamConnector for VsockUpstream {
    fn connect(&self) -> io::Result<HostStream> {
        (crate::remote_proxy::vsock_connector(PORT_AIOS))()
    }
}

type Closer = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Upstream {
    closed: bool,
    closer: Option<Closer>,
}

/// One client and its upstream, so that any thread can end both.
struct Link {
    client: UnixStream,
    upstream: Mutex<Upstream>,
}

impl Link {
    /// Takes the upstream's closer; `false`, with the upstream shut, when the
    /// link was closed while it was being opened.
    fn attach(&self, closer: Closer) -> bool {
        let mut upstream = crate::mux::lock(&self.upstream);
        if upstream.closed {
            closer();
            return false;
        }
        upstream.closer = Some(closer);
        true
    }

    fn is_closed(&self) -> bool {
        crate::mux::lock(&self.upstream).closed
    }

    /// Ends every read and write waiting on either side.
    fn close(&self) {
        let mut upstream = crate::mux::lock(&self.upstream);
        upstream.closed = true;
        let _ = self.client.shutdown(Shutdown::Both);
        if let Some(closer) = upstream.closer.take() {
            closer();
        }
    }
}

/// Copies whole frames until `from` ends between two (`Ok`), counting them in
/// `frames`.
fn relay_frames(from: &mut dyn Read, to: &mut dyn Write, frames: &mut u64) -> io::Result<()> {
    let mut buf = [0u8; CHUNK];
    loop {
        let mut header = [0u8; 4];
        let first = loop {
            match from.read(&mut header) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                read => break read?,
            }
        };
        if first == 0 {
            return Ok(());
        }
        from.read_exact(&mut header[first..])?;
        let mut left = u32::from_le_bytes(header) as usize;
        if left == 0 || left > MAX_AIOS_FRAME_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame length {left} is out of range")));
        }
        to.write_all(&header)?;
        while left > 0 {
            let want = left.min(CHUNK);
            match from.read(&mut buf[..want]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    to.write_all(&buf[..n])?;
                    left -= n;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        to.flush()?;
        *frames += 1;
    }
}

/// A bad length is worth a line; a stream that broke because the other side
/// closed is not.
fn report(who: &str, result: io::Result<()>) {
    if let Err(err) = result {
        if err.kind() == io::ErrorKind::InvalidData {
            eprintln!("agent-init: AI relay: {who}: {err}");
        }
    }
}

/// Serves one client to its end.
fn serve(link: &Link, upstream: &dyn UpstreamConnector) -> io::Result<()> {
    let HostStream { mut reader, mut writer, closer } = upstream.connect()?;
    if !link.attach(closer) {
        return Ok(());
    }
    thread::scope(|scope| {
        thread::Builder::new().name("agent-aios-down".into()).spawn_scoped(scope, move || {
            let mut replies = 0;
            let result = relay_frames(&mut reader, &mut &link.client, &mut replies);
            if replies == 0 && !link.is_closed() {
                eprintln!("agent-init: AI relay: the host closed port {PORT_AIOS} without a reply (is it enabled for this VM?)");
            }
            report("host", result);
            link.close();
        })?;
        report("client", relay_frames(&mut &link.client, &mut writer, &mut 0));
        link.close();
        Ok(())
    })
}

struct Client {
    link: Weak<Link>,
    thread: JoinHandle<()>,
}

fn accept_client(client: UnixStream, upstream: &Arc<dyn UpstreamConnector>, clients: &mut Vec<Client>) -> io::Result<()> {
    // macOS hands the listener's non-blocking mode on to the client.
    client.set_nonblocking(false)?;
    clients.retain(|client| !client.thread.is_finished());
    if clients.len() >= MAX_AIOS_CLIENTS {
        let frame = [&(BUSY.len() as u32).to_le_bytes()[..], BUSY.as_bytes()].concat();
        return (&client).write_all(&frame);
    }
    let link = Arc::new(Link { client, upstream: Mutex::default() });
    let weak = Arc::downgrade(&link);
    let upstream = upstream.clone();
    let thread = thread::Builder::new().name("agent-aios".into()).spawn(move || {
        if let Err(err) = serve(&link, &*upstream) {
            eprintln!("agent-init: AI relay: cannot reach the host: {err}");
        }
        link.close();
    })?;
    clients.push(Client { link: weak, thread });
    Ok(())
}

/// Accepts until `wake` is hung up, then ends and joins every client.
fn accept_loop(listener: UnixListener, wake: UnixStream, upstream: Arc<dyn UpstreamConnector>) {
    let mut clients = Vec::new();
    loop {
        match wait_ready(listener.as_raw_fd(), POLLIN, wake.as_raw_fd()) {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => {
                eprintln!("agent-init: AI relay stopped: {err}");
                break;
            }
        }
        let accepted = listener.accept().and_then(|(client, _)| accept_client(client, &upstream, &mut clients));
        match accepted {
            Ok(()) => {}
            Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {}
            // Out of descriptors or threads: the client waits for the next try.
            Err(err) => {
                eprintln!("agent-init: AI relay accept: {err}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    for client in clients {
        if let Some(link) = client.link.upgrade() {
            link.close();
        }
        let _ = client.thread.join();
    }
}

/// Binds `path` for its owner only, replacing a socket nobody listens on (and
/// nothing else). The directory is left as it is: `/run` is shared.
fn bind(path: &Path) -> io::Result<UnixListener> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => match UnixStream::connect(path) {
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path)?,
            Ok(_) => return Err(io::Error::new(io::ErrorKind::AddrInUse, "the socket is in use")),
            Err(err) => return Err(err),
        },
        Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the path holds something that is not a socket")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(path)?;
    let owner_only = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    if let Err(err) = owner_only.and_then(|()| listener.set_nonblocking(true)) {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(listener)
}

/// The running relay. Dropping it stops it.
pub struct AiosRelay {
    path: PathBuf,
    /// Hanging up the stream stops the accept thread.
    running: Option<(UnixStream, JoinHandle<()>)>,
}

impl AiosRelay {
    /// Listens on `path` and returns at once; `upstream` is opened per client.
    pub fn start(path: &Path, upstream: Arc<dyn UpstreamConnector>) -> io::Result<AiosRelay> {
        let listener = bind(path)?;
        let spawned = UnixStream::pair().and_then(|(waker, wake)| {
            let thread = thread::Builder::new().name("agent-aios-accept".into()).spawn(move || accept_loop(listener, wake, upstream))?;
            Ok((waker, thread))
        });
        match spawned {
            Ok(running) => Ok(AiosRelay { path: path.to_path_buf(), running: Some(running) }),
            Err(err) => {
                let _ = fs::remove_file(path);
                Err(err)
            }
        }
    }

    /// Ends every connection, joins every thread and removes the socket.
    pub fn stop(&mut self) {
        let Some((waker, thread)) = self.running.take() else { return };
        drop(waker);
        let _ = thread.join();
        let _ = fs::remove_file(&self.path);
    }
}

impl Drop for AiosRelay {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(2);

    fn frame(body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32).to_le_bytes()[..], body].concat()
    }

    fn read_body(stream: &mut UnixStream) -> Vec<u8> {
        let mut header = [0; 4];
        stream.read_exact(&mut header).unwrap();
        let mut body = vec![0; u32::from_le_bytes(header) as usize];
        stream.read_exact(&mut body).unwrap();
        body
    }

    /// The stream ended: end of file, or the reset a close with unread bytes gives.
    fn assert_closed(stream: &mut UnixStream) {
        match stream.read(&mut [0; 1]) {
            Ok(0) => {}
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
            other => panic!("still open: {other:?}"),
        }
    }

    fn client(path: &Path) -> UnixStream {
        let stream = UnixStream::connect(path).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        stream
    }

    /// A client that got an upstream. A slot frees only when its thread ends,
    /// just after its streams closed: until then a new client is told `busy`.
    fn admit(path: &Path, hosts: &std::sync::mpsc::Receiver<UnixStream>) -> (UnixStream, UnixStream) {
        let connect = || {
            let next = client(path);
            next.set_nonblocking(true).unwrap();
            next
        };
        let mut next = connect();
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            assert!(std::time::Instant::now() < deadline, "no slot freed");
            if let Ok(host) = hosts.recv_timeout(Duration::from_millis(1)) {
                next.set_nonblocking(false).unwrap();
                return (next, host);
            }
            if next.read(&mut [0; 1]).is_ok() {
                next = connect();
            }
        }
    }

    #[test]
    fn relays_frames_bounds_them_caps_clients_and_stops() {
        let path = std::env::temp_dir().join(format!("aios-{}.sock", std::process::id()));
        // The host end of every upstream stream, in the order they were opened.
        let (opened, hosts) = std::sync::mpsc::channel();
        let upstream = move || {
            let (guest, host) = UnixStream::pair()?;
            host.set_read_timeout(Some(WAIT))?;
            opened.send(host).map_err(io::Error::other)?;
            let (reader, closer) = (guest.try_clone()?, guest.try_clone()?);
            Ok(HostStream { reader: Box::new(reader), writer: Box::new(guest), closer: Box::new(move || drop(closer.shutdown(Shutdown::Both))) })
        };

        // A socket a dead run left behind is replaced; a live one and a file are not.
        let _ = fs::remove_file(&path);
        drop(UnixListener::bind(&path).unwrap());
        let mut relay = AiosRelay::start(&path, Arc::new(upstream.clone())).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(AiosRelay::start(&path, Arc::new(upstream.clone())).err().unwrap().kind(), io::ErrorKind::AddrInUse);
        // That look at the live socket was a client that left at once.
        drop(hosts.recv_timeout(WAIT).unwrap());

        // Both ways, up to the longest frame.
        let (mut guest, mut host) = admit(&path, &hosts);
        guest.write_all(&frame(br#"{"req_id":"1"}"#)).unwrap();
        assert_eq!(read_body(&mut host), br#"{"req_id":"1"}"#);
        host.write_all(&frame(br#"{"req_id":"1","ok":true}"#)).unwrap();
        assert_eq!(read_body(&mut guest), br#"{"req_id":"1","ok":true}"#);
        let longest = frame(&vec![b'x'; MAX_AIOS_FRAME_BYTES]);
        thread::scope(|scope| {
            scope.spawn(|| (&guest).write_all(&longest).unwrap());
            assert_eq!(read_body(&mut host).len(), MAX_AIOS_FRAME_BYTES);
        });

        // A length out of range, either way, closes both and passes nothing on.
        guest.write_all(&(MAX_AIOS_FRAME_BYTES as u32 + 1).to_le_bytes()).unwrap();
        assert_closed(&mut host);
        assert_closed(&mut guest);
        let (mut guest, mut host) = admit(&path, &hosts);
        host.write_all(&0u32.to_le_bytes()).unwrap();
        assert_closed(&mut guest);
        assert_closed(&mut host);

        // Eight at once; the ninth is told why. One leaving makes room.
        let mut open: Vec<(UnixStream, UnixStream)> = (0..MAX_AIOS_CLIENTS).map(|_| admit(&path, &hosts)).collect();
        let mut ninth = client(&path);
        assert_eq!(read_body(&mut ninth), BUSY.as_bytes());
        assert_closed(&mut ninth);
        assert!(hosts.try_recv().is_err(), "no upstream for a refused client");
        let (gone, mut its_host) = open.pop().unwrap();
        drop(gone);
        assert_closed(&mut its_host);
        let (mut next, _next_host) = admit(&path, &hosts);

        // The host going closes its client.
        let (mut guest, host) = open.pop().unwrap();
        drop(host);
        assert_closed(&mut guest);

        relay.stop();
        assert!(!path.exists());
        assert_closed(&mut next);
        for (mut guest, mut host) in open {
            assert_closed(&mut guest);
            assert_closed(&mut host);
        }

        fs::write(&path, b"keep").unwrap();
        assert_eq!(AiosRelay::start(&path, Arc::new(upstream)).err().unwrap().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        fs::remove_file(&path).unwrap();
    }
}

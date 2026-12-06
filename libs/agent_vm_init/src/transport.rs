//! The one byte stream between the guest init and the host supervisor.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::TcpStream;

/// The guest's end of the control channel: virtio-vsock in a VM, a loopback
/// TCP or Unix stream when the init runs on the host for tests and previews.
pub enum GuestTransport {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    /// An `AF_VSOCK` stream (or any other stream descriptor).
    Fd(File),
}

impl GuestTransport {
    /// Connects to the host over virtio-vsock: the host's context id and the
    /// protocol's port.
    #[cfg(target_os = "linux")]
    pub fn connect_vsock_host() -> io::Result<GuestTransport> {
        use makepad_agent_vm_proto::{VSOCK_CID_HOST, VSOCK_PORT};
        Ok(GuestTransport::Fd(crate::sys::vsock_connect(VSOCK_CID_HOST, VSOCK_PORT)?))
    }

    /// Connects to a supervisor listening on loopback TCP.
    pub fn connect_tcp(addr: std::net::SocketAddr) -> io::Result<GuestTransport> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        Ok(GuestTransport::Tcp(stream))
    }

    /// Connects to a supervisor listening on a Unix socket.
    #[cfg(unix)]
    pub fn connect_unix(path: &std::path::Path) -> io::Result<GuestTransport> {
        Ok(GuestTransport::Unix(std::os::unix::net::UnixStream::connect(path)?))
    }

    /// The read half and the write half, each its own handle on the stream.
    pub fn split(self) -> io::Result<(Box<dyn Read + Send>, Box<dyn Write + Send>)> {
        Ok(match self {
            GuestTransport::Tcp(stream) => (Box::new(stream.try_clone()?), Box::new(stream)),
            #[cfg(unix)]
            GuestTransport::Unix(stream) => (Box::new(stream.try_clone()?), Box::new(stream)),
            GuestTransport::Fd(file) => (Box::new(file.try_clone()?), Box::new(file)),
        })
    }
}

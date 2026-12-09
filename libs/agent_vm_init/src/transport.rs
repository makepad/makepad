//! The one byte stream between the guest init and the host supervisor.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Shuts the transport down from any thread: the read on its read half,
/// waiting or next, fails, and a socket takes no more writes.
pub type Closer = Arc<dyn Fn() + Send + Sync>;

type Halves = (Box<dyn Read + Send>, Box<dyn Write + Send>, Box<dyn Fn() + Send + Sync>);

/// The arm64 soft VM's agent port: virtio-console port 1
/// (`"makepad.agent.v1"`), a raw binary stream with no TTY layer.
pub const VIRTIO_PORT_PATH: &str = "/dev/vport0p1";

/// The guest's end of the control channel: virtio-vsock in a VM, a
/// virtio-console port in the arm64 soft VM, a loopback TCP or Unix stream
/// when the init runs on the host for tests and previews.
pub enum GuestTransport {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    /// An `AF_VSOCK` stream, a virtio-console port (or any other stream
    /// descriptor).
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

    /// Opens a virtio-console port (`VIRTIO_PORT_PATH` in the soft VM) for
    /// reading and writing. The port is a plain character device: frames go
    /// over it as over any stream.
    pub fn open_virtio_port(path: &Path) -> io::Result<GuestTransport> {
        let port = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        Ok(GuestTransport::Fd(port))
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

    /// The read half, the write half (each its own handle on the stream)
    /// and the [`Closer`] that shuts both down.
    pub fn split(self) -> io::Result<(Box<dyn Read + Send>, Box<dyn Write + Send>, Closer)> {
        let (inner, writer, shut): Halves = match self {
            GuestTransport::Tcp(stream) => {
                let shut = stream.try_clone()?;
                (Box::new(stream.try_clone()?), Box::new(stream), Box::new(move || drop(shut.shutdown(Shutdown::Both))))
            }
            #[cfg(unix)]
            GuestTransport::Unix(stream) => {
                let shut = stream.try_clone()?;
                (Box::new(stream.try_clone()?), Box::new(stream), Box::new(move || drop(shut.shutdown(Shutdown::Both))))
            }
            GuestTransport::Fd(file) => fd_halves(file)?,
        };
        let closed = Arc::new(AtomicBool::new(false));
        let reader = Guarded { inner, closed: closed.clone() };
        let closer: Closer = Arc::new(move || {
            closed.store(true, Ordering::Release);
            shut();
        });
        Ok((Box::new(reader), writer, closer))
    }
}

/// A read half that fails once its [`Closer`] ran, whatever the read itself
/// returned.
struct Guarded {
    inner: Box<dyn Read + Send>,
    closed: Arc<AtomicBool>,
}

impl Read for Guarded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = if self.closed.load(Ordering::Acquire) { Ok(0) } else { self.inner.read(buf) };
        if self.closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the transport was shut down"));
        }
        read
    }
}

/// A descriptor's halves. No `shutdown` reaches a read or a write waiting
/// on a character device (the soft VM's port), so the descriptor is made
/// non-blocking and each half waits for it or for a wake socket the closer
/// hangs up, which ends that wait; the closer also shuts a socket (vsock)
/// down.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn fd_halves(file: File) -> io::Result<Halves> {
    use crate::sys::{wait_ready, POLLIN, POLLOUT};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    struct Waking(File, UnixStream);
    impl Waking {
        /// `op` until it does not have to wait, waiting for `events`
        /// between tries; an error once the closer ran.
        fn retry<T>(&mut self, events: std::os::raw::c_short, mut op: impl FnMut(&mut File) -> io::Result<T>) -> io::Result<T> {
            loop {
                match op(&mut self.0) {
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    done => return done,
                }
                if !wait_ready(self.0.as_raw_fd(), events, self.1.as_raw_fd())? {
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the transport was shut down"));
                }
            }
        }
    }
    impl Read for Waking {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.retry(POLLIN, |file| file.read(buf))
        }
    }
    impl Write for Waking {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.retry(POLLOUT, |file| file.write(buf))
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
    crate::sys::set_nonblocking(file.as_raw_fd())?;
    let (wake, waker) = UnixStream::pair()?;
    let shut = file.try_clone()?;
    let reader = Waking(file.try_clone()?, wake.try_clone()?);
    Ok((Box::new(reader), Box::new(Waking(file, wake)), Box::new(move || {
        crate::sys::shutdown_socket(shut.as_raw_fd());
        drop(waker.shutdown(Shutdown::Both));
    })))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn fd_halves(file: File) -> io::Result<Halves> {
    Ok((Box::new(file.try_clone()?), Box::new(file), Box::new(|| {})))
}

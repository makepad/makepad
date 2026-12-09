//! PID 1's accel broker (Plan §5.2.3): many `softvm-accel-shim` runs, one
//! transport.
//!
//! Each shim connects to the broker's Unix socket and speaks the protocol's
//! own framing: one `AccelOpen` first, then `AccelCredit` as it writes its
//! stdout (and `AccelCancel` if it gives up). The broker gives the run a
//! stream id from [`STREAM_ACCEL_BASE`](makepad_agent_vm_proto::STREAM_ACCEL_BASE)
//! up ([`StreamTable::open_accel`]), forwards the shim's frames to the host
//! on it, and relays the host's `AccelEvent`s back to the shim. After the
//! final `Done` or `Fallback` it shuts the socket's write side only, so the
//! shim reads that final event whole while its last credit still goes out.
//!
//! At most [`MAX_ACCEL_SESSIONS`] shims are served at once; one more is told
//! to run the real tool (`Fallback`) before any thread is started for it.
//! A shim that goes away before the host's `Done` or `Fallback` (its reader
//! closed the pipe and it died of `SIGPIPE`, or it was killed) ends in an
//! `AccelCancel` to the host, so the host stops walking the workspace at
//! once. The cancel goes out while the run's id is still taken, so it can
//! never reach a later run. Nothing a shim does can stall the transport:
//! events for a shim that stops reading queue without blocking the
//! transport's reader, and past `ACCEL_QUEUE_BYTES` the run is cut off and
//! cancelled ([`StreamTable::deliver_accel`]). [`AccelBroker::stop`] shuts
//! every accepted socket, a shim that never sent its first frame included.
use crate::mux::{lock, FrameSink, StreamTable};
use makepad_agent_vm_proto::io::{read_frame, write_frame};
use makepad_agent_vm_proto::{AccelEventKind, Frame, FrameDecoder, Message};
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Where the broker listens in the guest.
pub const ACCEL_SOCKET: &str = "/run/agent-vm/accel.sock";
/// The environment variable that names the accel socket to agents.
pub const ACCEL_ENV: &str = "MAKEPAD_AGENT_VM_ACCEL";
/// Shims served at once (each holds one connection, two threads and at most
/// one accel stream); the host's own cap is the same.
pub const MAX_ACCEL_SESSIONS: usize = 64;

/// Whether `kind` ends a run.
fn is_final(kind: &AccelEventKind) -> bool {
    matches!(kind, AccelEventKind::Done(_) | AccelEventKind::Fallback)
}

/// Tells a shim to run the real tool (the broker could not start the run).
fn refuse(client: &mut UnixStream) {
    let _ = write_frame(client, 0, &Message::AccelEvent(AccelEventKind::Fallback));
    let _ = client.shutdown(Shutdown::Write);
}

/// The accepted shims, so `stop` can shut each one.
#[derive(Default)]
struct Clients {
    next: u64,
    open: HashMap<u64, UnixStream>,
    stopped: bool,
}

impl Clients {
    /// Admits `client` under the session cap, keeping a handle to it.
    fn admit(&mut self, client: &UnixStream) -> Option<u64> {
        if self.stopped || self.open.len() >= MAX_ACCEL_SESSIONS {
            return None;
        }
        let handle = client.try_clone().ok()?;
        let key = self.next;
        self.next += 1;
        self.open.insert(key, handle);
        Some(key)
    }
}

/// Serves one shim connection until its run ends or the shim goes away.
fn serve(mut client: UnixStream, sink: FrameSink, streams: StreamTable) {
    let mut decoder = FrameDecoder::new();
    let open = match read_frame(&mut client, &mut decoder) {
        Ok(Some(Frame { message: open @ Message::AccelOpen(_), .. })) => open,
        // Anything else first is not a shim.
        _ => return,
    };
    let Some((id, events)) = streams.open_accel() else {
        return refuse(&mut client);
    };
    if sink.send(id, &open).is_err() {
        streams.remove(id);
        return refuse(&mut client);
    }
    // Set before the final event goes out, so a shim that exits on it is
    // never mistaken for one that went away mid-run.
    let finished = Arc::new(AtomicBool::new(false));

    // Host to shim, on its own thread. It ends with the run, when the run is
    // cut off or the transport closes (the events end), or when the shim
    // cannot be written to; it then shuts the socket's write side: the shim
    // reads to the end, and the read below goes on until the shim closes.
    let spawned = client.try_clone().and_then(|mut to_shim| {
        let finished = finished.clone();
        std::thread::Builder::new().name("agent-accel-down".to_string()).spawn(move || {
            for kind in events {
                let last = is_final(&kind);
                if last {
                    finished.store(true, Ordering::SeqCst);
                }
                if write_frame(&mut to_shim, 0, &Message::AccelEvent(kind)).is_err() || last {
                    break;
                }
            }
            let _ = to_shim.flush();
            let _ = to_shim.shutdown(Shutdown::Write);
        })
    });
    if spawned.is_err() {
        if streams.cut_off(id) {
            let _ = sink.send(id, &Message::AccelCancel);
        }
        streams.remove(id);
        return refuse(&mut client);
    }

    // Shim to host, on this thread: credit, or the end of the shim.
    loop {
        match read_frame(&mut client, &mut decoder) {
            Ok(Some(Frame { message: Message::AccelCredit { bytes }, .. })) => {
                if sink.send(id, &Message::AccelCredit { bytes }).is_err() {
                    break;
                }
            }
            // A cancel, end of file, a broken socket, or anything that is
            // not a shim's frame: the run is over for this shim.
            _ => break,
        }
    }
    // The cancel goes out while `id` is still taken, then the id is freed.
    if !finished.swap(true, Ordering::SeqCst) && streams.cut_off(id) {
        let _ = sink.send(id, &Message::AccelCancel);
    }
    streams.remove(id);
    let _ = client.shutdown(Shutdown::Both);
}

/// The running broker.
pub struct AccelBroker {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    clients: Arc<Mutex<Clients>>,
    accept: Mutex<Option<JoinHandle<()>>>,
}

impl AccelBroker {
    /// Listens on the Unix socket `path`, replacing a socket a previous run
    /// left there (and nothing else).
    pub fn start(path: &Path, sink: FrameSink, streams: StreamTable) -> io::Result<AccelBroker> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the accel socket path holds something that is not a socket",
                ));
            }
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        let stop = Arc::new(AtomicBool::new(false));
        let clients: Arc<Mutex<Clients>> = Arc::default();
        let (thread_stop, thread_clients) = (stop.clone(), clients.clone());
        let accept = std::thread::Builder::new().name("agent-accel".to_string()).spawn(move || {
            for client in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut client) = client else { continue };
                let Some(key) = lock(&thread_clients).admit(&client) else {
                    refuse(&mut client);
                    continue;
                };
                let (sink, streams, clients) = (sink.clone(), streams.clone(), thread_clients.clone());
                let spawned = std::thread::Builder::new().name("agent-accel-conn".to_string()).spawn(move || {
                    serve(client, sink, streams);
                    lock(&clients).open.remove(&key);
                });
                if spawned.is_err() {
                    // The client went down with the closure: the shim reads
                    // end of file and runs the real tool.
                    lock(&thread_clients).open.remove(&key);
                }
            }
        })?;
        Ok(AccelBroker { path: path.to_path_buf(), stop, clients, accept: Mutex::new(Some(accept)) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Shims being served now.
    pub fn sessions(&self) -> usize {
        lock(&self.clients).open.len()
    }

    /// Stops accepting, shuts every accepted socket (their runs end in an
    /// `AccelCancel` while the transport is up) and removes the socket.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let mut clients = lock(&self.clients);
            clients.stopped = true;
            for (_, client) in clients.open.drain() {
                let _ = client.shutdown(Shutdown::Both);
            }
        }
        // Wakes the accept loop, which then sees `stop` and ends.
        let woken = UnixStream::connect(&self.path).is_ok();
        let _ = std::fs::remove_file(&self.path);
        if let Some(accept) = lock(&self.accept).take() {
            if woken {
                let _ = accept.join();
            }
        }
    }
}

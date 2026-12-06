//! Guest surfaces. A program in the guest that has a picture to show (a
//! compositor bridge, a framebuffer grabber, an app under test) connects to
//! the surface socket and writes `SurfaceFrame` frames in the protocol's own
//! framing; the init checks each one and relays it to the host, which draws
//! it in the Makepad widget.

use crate::mux::FrameSink;
use makepad_agent_vm_proto::io::read_frame;
use makepad_agent_vm_proto::{check_surface, FrameDecoder, Message, STREAM_SURFACE};
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The environment variable that names the surface socket to agents.
pub const SURFACE_ENV: &str = "MAKEPAD_AGENT_VM_SURFACE";

fn relay(mut client: UnixStream, sink: FrameSink) {
    let mut decoder = FrameDecoder::new();
    // Anything but a well-formed surface ends the connection: a client that
    // speaks something else is not a surface source.
    while let Ok(Some(frame)) = read_frame(&mut client, &mut decoder) {
        let Message::SurfaceFrame { width, height, stride, format, pixels } = &frame.message else {
            break;
        };
        if check_surface(*width, *height, *stride, *format, pixels.len()).is_err() {
            break;
        }
        if sink.send(STREAM_SURFACE, &frame.message).is_err() {
            break;
        }
    }
}

/// The running relay.
pub struct SurfaceRelay {
    path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl SurfaceRelay {
    /// Listens on the Unix socket `path`, replacing a socket a previous run
    /// left there (and nothing else).
    pub fn start(path: &Path, sink: FrameSink) -> io::Result<SurfaceRelay> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the surface socket path holds something that is not a socket",
                ));
            }
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        std::thread::Builder::new().name("agent-surface".to_string()).spawn(move || {
            for client in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(client) = client else { continue };
                let sink = sink.clone();
                let _ = std::thread::Builder::new()
                    .name("agent-surface-conn".to_string())
                    .spawn(move || relay(client, sink));
            }
        })?;
        Ok(SurfaceRelay { path: path.to_path_buf(), stop })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stops accepting and removes the socket.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        let _ = std::fs::remove_file(&self.path);
    }
}

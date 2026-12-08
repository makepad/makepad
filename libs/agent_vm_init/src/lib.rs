//! The guest side of the agent micro-VM.
//!
//! [`run_guest`] serves one host supervisor over one [`GuestTransport`]:
//!
//! - `SpawnAgent` starts a program in a PTY ([`pty`]); `PtyIn`, `Resize` and
//!   `Signal` drive it; `PtyOut` and `ExitStatus` come back on its stream.
//! - A proxy shim on loopback ([`proxy_shim`]) handles guest network connections:
//!   every connection becomes a `ProxyConnect` stream the host decides on.
//! - Unix sockets ([`remote_proxy`]) bridge the host's browser and clipboard ports.
//! - A surface socket ([`surface`]) relays pictures to the host.
//!
//! In the VM this runs under PID 1 over virtio-vsock (see `main.rs` and
//! [`boot`]). On the host the same loop runs over a loopback stream, which is
//! how the tests and the no-kernel preview drive it.
//!
//! Unsafe code lives only in [`sys`].

#![deny(unsafe_code)]

#[cfg(target_os = "linux")]
pub mod boot;
pub mod mux;
pub mod proxy_shim;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod pty;
#[cfg(unix)]
pub mod remote_proxy;
#[cfg(unix)]
pub mod surface;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod sys;
pub mod transport;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

pub use transport::GuestTransport;

use makepad_agent_vm_proto::io::read_frame;
use makepad_agent_vm_proto::{FrameDecoder, Message, STREAM_CONTROL};
use mux::{FrameSink, ProxyEvent, StreamTable};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Instant;

/// The port the proxy shim listens on in the guest.
pub const PROXY_PORT: u16 = 8080;

/// How one guest init is set up.
#[derive(Clone, Debug)]
pub struct GuestConfig {
    /// Where the proxy shim listens. Port 0 picks a free port (host runs,
    /// where 8080 may be taken).
    pub proxy_bind: SocketAddr,
    /// The directory agents start in when `SpawnAgent` names none.
    pub default_cwd: PathBuf,
    /// The environment every agent starts with, before the proxy variables
    /// and the ones `SpawnAgent` brings. Nothing is inherited from the init's
    /// own environment.
    pub base_env: Vec<(String, String)>,
    /// The Unix socket guest programs send surfaces to; `None` for no relay.
    pub surface_socket: Option<PathBuf>,
    /// Starts the remote_proxy Unix sockets for the host's browser and clipboard ports.
    pub enable_remote_bridge: bool,
}

impl GuestConfig {
    /// The init in the VM: the proxy on 127.0.0.1:8080, agents in `/workspace`.
    pub fn pid1() -> Self {
        Self {
            proxy_bind: SocketAddr::from((Ipv4Addr::LOCALHOST, PROXY_PORT)),
            default_cwd: PathBuf::from("/workspace"),
            base_env: vec![
                (
                    "PATH".to_string(),
                    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
                ),
                ("HOME".to_string(), "/root".to_string()),
                ("USER".to_string(), "root".to_string()),
                ("TERM".to_string(), "xterm-256color".to_string()),
                ("LANG".to_string(), "C.UTF-8".to_string()),
            ],
            surface_socket: Some(PathBuf::from("/run/agent-vm/surface.sock")),
            enable_remote_bridge: true,
        }
    }

    /// The init on the host (tests, the no-kernel preview): a free proxy
    /// port, the current directory, a plain `PATH`, no surface socket.
    pub fn local() -> Self {
        Self {
            proxy_bind: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            default_cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            base_env: vec![
                ("PATH".to_string(), "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_string()),
                ("TERM".to_string(), "xterm-256color".to_string()),
            ],
            surface_socket: None,
            enable_remote_bridge: false,
        }
    }
}

/// The variables that send an agent's HTTP clients through the shim at `url`.
pub fn proxy_env(url: &str) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        env.push((name.to_string(), url.to_string()));
    }
    for name in ["NO_PROXY", "no_proxy"] {
        env.push((name.to_string(), "localhost,127.0.0.1".to_string()));
    }
    env
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod agents {
    use super::*;
    use crate::mux::lock;
    use crate::pty::{spawn_agent, AgentSession, SpawnSpec};
    use makepad_agent_vm_proto::SIGKILL;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// The agents that run, by the stream each one talks on.
    #[derive(Default)]
    pub struct Agents {
        sessions: Arc<Mutex<HashMap<u32, AgentSession>>>,
    }

    impl Agents {
        pub fn spawn(&self, stream_id: u32, spec: SpawnSpec, sink: &FrameSink) {
            let mut sessions = lock(&self.sessions);
            let result = if sessions.contains_key(&stream_id) {
                Err(io::Error::new(io::ErrorKind::AlreadyExists, "an agent already runs on this stream"))
            } else {
                let table = self.sessions.clone();
                spawn_agent(stream_id, &spec, sink.clone(), move |pid| {
                    let mut sessions = lock(&table);
                    if sessions.get(&stream_id).is_some_and(|s| s.pid() == pid) {
                        sessions.remove(&stream_id);
                    }
                })
            };
            match result {
                Ok(session) => {
                    sessions.insert(stream_id, session);
                }
                Err(err) => {
                    drop(sessions);
                    let text = format!("agent-init: cannot start {:?}: {err}\r\n", spec.bin);
                    let _ = sink.send(stream_id, &Message::PtyOut { data: text.into_bytes() });
                    let _ = sink.send(stream_id, &Message::ExitStatus { code: 127, signal: 0 });
                }
            }
        }

        pub fn write(&self, stream_id: u32, data: Vec<u8>) {
            if let Some(session) = lock(&self.sessions).get(&stream_id) {
                session.write(data);
            }
        }

        pub fn resize(&self, stream_id: u32, cols: u16, rows: u16) {
            if let Some(session) = lock(&self.sessions).get(&stream_id) {
                let _ = session.resize(cols, rows);
            }
        }

        pub fn signal(&self, stream_id: u32, signum: i32) {
            if let Some(session) = lock(&self.sessions).get(&stream_id) {
                let _ = session.signal(signum);
            }
        }

        /// The host is gone: no agent outlives it.
        pub fn kill_all(&self) {
            for session in lock(&self.sessions).values() {
                let _ = session.signal(SIGKILL);
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod agents {
    use super::*;

    /// No PTY on this platform: every spawn is refused.
    #[derive(Default)]
    pub struct Agents;

    pub struct SpawnSpec {
        pub bin: String,
        pub args: Vec<String>,
        pub env: Vec<(String, String)>,
        pub cwd: PathBuf,
        pub cols: u16,
        pub rows: u16,
    }

    impl Agents {
        pub fn spawn(&self, stream_id: u32, spec: SpawnSpec, sink: &FrameSink) {
            let text = format!("agent-init: cannot start {:?}: no PTY on this platform\r\n", spec.bin);
            let _ = sink.send(stream_id, &Message::PtyOut { data: text.into_bytes() });
            let _ = sink.send(stream_id, &Message::ExitStatus { code: 127, signal: 0 });
        }
        pub fn write(&self, _stream_id: u32, _data: Vec<u8>) {}
        pub fn resize(&self, _stream_id: u32, _cols: u16, _rows: u16) {}
        pub fn signal(&self, _stream_id: u32, _signum: i32) {}
        pub fn kill_all(&self) {}
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use pty::SpawnSpec;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use agents::SpawnSpec;

/// Serves the host on `transport` until the host closes it. Returns `Ok` on a
/// clean close and the error on a broken stream or a protocol violation;
/// either way every agent is killed and every proxied stream closed first.
pub fn run_guest(transport: GuestTransport, config: GuestConfig) -> io::Result<()> {
    let started = Instant::now();
    let (mut reader, writer) = transport.split()?;
    let sink = FrameSink::new(writer);
    let streams = StreamTable::default();
    let agents = agents::Agents::default();

    // Without the shim agents have no network at all, which is the safe way
    // for it to fail; they still run.
    let shim = match proxy_shim::ProxyShim::start(config.proxy_bind, sink.clone(), streams.clone()) {
        Ok(shim) => Some(shim),
        Err(err) => {
            eprintln!("agent-init: proxy shim on {} failed: {err}", config.proxy_bind);
            None
        }
    };
    let mut agent_env = config.base_env.clone();
    if let Some(shim) = &shim {
        agent_env.extend(proxy_env(&shim.url()));
    }

    #[cfg(target_os = "linux")]
    let remote_bridge = if config.enable_remote_bridge {
        remote_proxy::RemoteProxy::start(remote_proxy::default_routes())
            .map_err(|err| eprintln!("agent-init: remote bridge failed: {err}"))
            .ok()
    } else {
        None
    };

    #[cfg(unix)]
    let surface_relay = config.surface_socket.as_ref().and_then(|path| {
        match surface::SurfaceRelay::start(path, sink.clone()) {
            Ok(relay) => {
                agent_env.push((surface::SURFACE_ENV.to_string(), path.display().to_string()));
                Some(relay)
            }
            Err(err) => {
                eprintln!("agent-init: surface socket {} failed: {err}", path.display());
                None
            }
        }
    });

    let mut decoder = FrameDecoder::new();
    let result = loop {
        let frame = match read_frame(&mut reader, &mut decoder) {
            Ok(Some(frame)) => frame,
            Ok(None) => break Ok(()),
            Err(err) => break Err(err),
        };
        let stream_id = frame.stream_id;
        match frame.message {
            Message::ControlPing { seq } => {
                let uptime_ms = started.elapsed().as_millis() as u64;
                if let Err(err) = sink.send(STREAM_CONTROL, &Message::ControlPong { seq, uptime_ms }) {
                    break Err(err);
                }
            }
            Message::SpawnAgent { bin, args, env, cwd, cols, rows } => {
                let mut full_env = agent_env.clone();
                full_env.extend(env);
                let cwd = if cwd.is_empty() { config.default_cwd.clone() } else { PathBuf::from(cwd) };
                agents.spawn(stream_id, SpawnSpec { bin, args, env: full_env, cwd, cols, rows }, &sink);
            }
            Message::PtyIn { data } => agents.write(stream_id, data),
            Message::Resize { cols, rows } => agents.resize(stream_id, cols, rows),
            Message::Signal { signum } => agents.signal(stream_id, signum),
            Message::ProxyConnectAck { ok, reason } => {
                streams.deliver(stream_id, ProxyEvent::Ack { ok, reason })
            }
            Message::ProxyData { data } => streams.deliver(stream_id, ProxyEvent::Data(data)),
            Message::ProxyClose => streams.deliver(stream_id, ProxyEvent::Close),
            // Guest-to-host messages have no meaning in this direction.
            Message::ControlPong { .. }
            | Message::PtyOut { .. }
            | Message::ExitStatus { .. }
            | Message::ProxyConnect { .. }
            | Message::SurfaceFrame { .. } => {}
        }
    };

    agents.kill_all();
    streams.close_all();
    if let Some(shim) = &shim {
        shim.stop();
    }
    #[cfg(target_os = "linux")]
    if let Some(bridge) = &remote_bridge {
        bridge.stop();
    }
    #[cfg(unix)]
    if let Some(relay) = &surface_relay {
        relay.stop();
    }
    result
}

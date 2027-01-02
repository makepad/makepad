//! The guest side of the agent micro-VM.
//!
//! [`run_guest`] serves one host supervisor over one [`GuestTransport`]:
//!
//! - `SpawnAgent` starts a program in a PTY ([`pty`]); `PtyIn`, `Resize` and
//!   `Signal` drive it; `PtyOut` and `ExitStatus` come back on its stream.
//! - `ExecOpen` starts a program on pipes instead ([`exec`]), with separate
//!   credited stdout and stderr, on a stream from `STREAM_EXEC_BASE` up.
//! - A proxy shim on loopback ([`proxy_shim`]) handles guest network connections:
//!   every connection becomes a `ProxyConnect` stream the host decides on.
//! - Unix sockets ([`remote_proxy`]) bridge the host's browser and clipboard ports.
//! - A Unix socket (`aios_relay`) gives guest AI programs the host's AI
//!   services on vsock port 5004; `main.rs` starts it, over vsock only.
//! - A surface socket ([`surface`]) relays pictures to the host.
//! - An accel socket ([`accel_broker`]) carries `softvm-accel-shim` runs of
//!   `rg`, `grep -r` and `find` to the host's `softvm.accel` ([`accel_shim`]).
//!
//! In the arm64 soft VM the session is a clone of a template snapshot, and
//! the init gates it ([`GuestConfig::resume_gate`]): it announces
//! `TemplateReady`, applies the host's `ResumeSeed` (kernel CSPRNG, then wall
//! clock) before it reads another frame and answers `ResumeAck`, and starts
//! no agent or exec, passes no input, resize or signal to one and mounts no
//! workspace before a seed was applied (a reseed that failed closes it
//! again).
//!
//! In the VM this runs under PID 1 over virtio-vsock or the soft VM's
//! virtio-console port (see `main.rs` and [`boot`]). On the host the same
//! loop runs over a loopback stream, which is how the tests and the
//! no-kernel preview drive it.
//!
//! Unsafe code lives only in [`sys`].

#![deny(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod accel_broker;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod accel_shim;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod aios_relay;
#[cfg(target_os = "linux")]
pub mod boot;
#[cfg(target_os = "linux")]
pub mod inputs;
pub mod boot_probe;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod exec;
pub mod mux;
pub mod proxy_shim;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod pty;
#[cfg(unix)]
pub mod remote_proxy;
#[cfg(unix)]
pub mod release;
#[cfg(unix)]
pub mod surface;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod sys;
pub mod transport;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

pub use transport::GuestTransport;

use makepad_agent_vm_proto::io::read_frame;
use makepad_agent_vm_proto::{FrameDecoder, Message, BUILD_ENV, BUILD_MOUNTS, BUILD_TMP, BUILD_TMP_VARS, STREAM_CONTROL};
use mux::{FrameSink, ProxyEvent, StreamTable};
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Instant;

/// The port the proxy shim listens on in the guest.
pub const PROXY_PORT: u16 = 8080;

/// Why the init refuses agents and mounts before the resume handshake.
pub const NOT_RESUMED: &str = "session not resumed";
const NOT_MOUNTED: &str = "build mounts not ready";
const RELEASED: &str = "the target disk was given back";
/// Where the build guest's private disk is mounted.
const BUILD_TARGET: &str = "/target";

/// The guest-kernel operations behind the resume handshake and the mount
/// gate. PID 1 in a Linux VM uses the real ones; an init on the host owns no
/// clock, kernel RNG or mount table, so there they refuse.
#[derive(Clone, Copy, Debug)]
pub struct GuestSystem {
    /// Seeds the kernel CSPRNG, then sets the wall clock to `epoch_ns`:
    /// `(clock_ok, rng_ok)`.
    pub apply_resume_seed: fn(&[u8; 64], u64) -> (bool, bool),
    /// Moves the wall clock forward to `epoch_ns`, never back; whether it moved.
    pub clock_sync: fn(u64) -> bool,
    /// Rescans PCI and requires a usable render node in a restored GPU clone.
    pub probe_gpu: fn() -> io::Result<()>,
    /// Requires a usable render node on the assigned PCI display controller.
    pub probe_pci_gpu: fn(u16, u16) -> io::Result<()>,
    /// Mounts the build guest's private writable target disk.
    pub mount_target: fn() -> io::Result<()>,
    /// Ends every process outside the init and leaves that disk's file system whole and read-only.
    pub release_target: fn() -> io::Result<()>,
    /// Presents the read-only workspace with a guest-private writable upper.
    pub mount_build_root: fn() -> io::Result<()>,
    /// Mounts the virtio-fs `tag` at `target`, read-only when asked.
    pub mount_workspace: fn(&str, &str, bool) -> io::Result<()>,
}

impl GuestSystem {
    /// The stand-ins of an init on the host: nothing is seeded, set or mounted.
    pub fn host() -> Self {
        Self {
            apply_resume_seed: |_, _| (false, false),
            clock_sync: |_| false,
            probe_gpu: || Err(io::Error::new(io::ErrorKind::Unsupported, "no GPU probe outside the VM")),
            probe_pci_gpu: |_, _| Err(io::Error::new(io::ErrorKind::Unsupported, "no GPU probe outside the VM")),
            mount_target: || Err(io::Error::new(io::ErrorKind::Unsupported, "no target disk outside the VM")),
            release_target: || Err(io::Error::new(io::ErrorKind::Unsupported, "no target disk outside the VM")),
            mount_build_root: || Err(io::Error::new(io::ErrorKind::Unsupported, "no build overlay outside the VM")),
            mount_workspace: |_, _, _| {
                Err(io::Error::new(io::ErrorKind::Unsupported, "no mounts outside the VM"))
            },
        }
    }

    /// PID 1's real operations in a Linux guest.
    #[cfg(target_os = "linux")]
    pub fn linux_pid1() -> Self {
        Self {
            apply_resume_seed: sys::apply_resume_seed,
            clock_sync: |epoch_ns| sys::set_realtime_forward(epoch_ns).unwrap_or(false),
            probe_gpu: boot::probe_gpu,
            probe_pci_gpu: boot::probe_pci_gpu,
            mount_target: boot::mount_target,
            release_target: release::request,
            mount_build_root: boot::mount_build_root,
            mount_workspace: boot::mount_workspace,
        }
    }

    /// [`linux_pid1`](Self::linux_pid1) in a Linux guest, [`host`](Self::host) elsewhere.
    pub fn pid1() -> Self {
        #[cfg(target_os = "linux")]
        return Self::linux_pid1();
        #[cfg(not(target_os = "linux"))]
        return Self::host();
    }
}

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
    /// The clone-resume gate: announce `TemplateReady`, refuse
    /// `SpawnAgent` and `MountWorkspace` and drop `PtyIn`, `Resize` and
    /// `Signal` until a `ResumeSeed` seeded the kernel RNG.
    pub resume_gate: bool,
    /// Offline build guest. Require the seed, private disk and ordered
    /// source and lease mounts before accepting work.
    pub devhub: bool,
    /// The Unix socket `softvm-accel-shim` connects to; `None` for no broker.
    pub accel_socket: Option<PathBuf>,
    /// What applies seeds, clock syncs and mounts.
    pub system: GuestSystem,
}

impl GuestConfig {
    /// The init in the VM: the proxy on 127.0.0.1:8080, agents in
    /// `/workspace`, the accel broker on `/run/agent-vm/accel.sock`, and the
    /// agent environment of Plan §5.1: `/usr/local/bin` (the accel shim's
    /// `rg`/`grep`/`find`) first on `PATH`, build output on tmpfs, git that
    /// never prompts and commits as `Agent`.
    pub fn pid1() -> Self {
        let env = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Self {
            proxy_bind: SocketAddr::from((Ipv4Addr::LOCALHOST, PROXY_PORT)),
            default_cwd: PathBuf::from("/workspace"),
            base_env: env(&[
                ("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"),
                ("HOME", "/root"),
                ("USER", "root"),
                ("TERM", "xterm-256color"),
                ("CARGO_TARGET_DIR", "/tmp/cargo-target"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_AUTHOR_NAME", "Agent"),
                ("GIT_AUTHOR_EMAIL", "agent@sandbox.local"),
                ("GIT_COMMITTER_NAME", "Agent"),
                ("GIT_COMMITTER_EMAIL", "agent@sandbox.local"),
                ("LANG", "C.UTF-8"),
                ("LC_ALL", "C.UTF-8"),
                ("USE_BUILTIN_RIPGREP", "0"),
            ]),
            surface_socket: Some(PathBuf::from("/run/agent-vm/surface.sock")),
            enable_remote_bridge: true,
            resume_gate: false,
            devhub: false,
            accel_socket: Some(PathBuf::from("/run/agent-vm/accel.sock")),
            system: GuestSystem::pid1(),
        }
    }

    /// PID 1 in the arm64 soft VM: [`pid1`](Self::pid1) with the resume gate.
    pub fn soft_vm() -> Self {
        Self { resume_gate: true, ..Self::pid1() }
    }

    /// A MakepadOS build guest over vsock. Only the supervisor is connected.
    pub fn devhub() -> Self {
        let mut config = Self {
            devhub: true,
            resume_gate: true,
            default_cwd: makepad_agent_vm_proto::BUILD_ROOT.into(),
            surface_socket: None,
            enable_remote_bridge: false,
            accel_socket: None,
            ..Self::pid1()
        };
        // No command runs before `boot::mount_target` has made `BUILD_TMP`.
        let env = || BUILD_ENV.iter().copied().chain(BUILD_TMP_VARS.map(|name| (name, BUILD_TMP)));
        config.base_env.retain(|(k, _)| !env().any(|(name, _)| k == name));
        config.base_env.extend(env().map(|(k, v)| (k.into(), v.into())));
        config
    }

    fn needs_seed(&self) -> bool {
        self.resume_gate || self.devhub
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
            resume_gate: false,
            devhub: false,
            accel_socket: None,
            system: GuestSystem::host(),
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
        /// Starts the agent, or tells the host it could not; an error is
        /// the sink's (the transport is gone).
        pub fn spawn(&self, stream_id: u32, spec: SpawnSpec, sink: &FrameSink) -> io::Result<()> {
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
                    Ok(())
                }
                Err(err) => {
                    drop(sessions);
                    let text = format!("agent-init: cannot start {:?}: {err}\r\n", spec.bin);
                    sink.send_urgent(stream_id, &Message::PtyOut { data: text.into_bytes() })?;
                    sink.send_urgent(stream_id, &Message::ExitStatus { code: 127, signal: 0 })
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
        pub fn spawn(&self, stream_id: u32, spec: SpawnSpec, sink: &FrameSink) -> io::Result<()> {
            let text = format!("agent-init: cannot start {:?}: no PTY on this platform\r\n", spec.bin);
            sink.send_urgent(stream_id, &Message::PtyOut { data: text.into_bytes() })?;
            sink.send_urgent(stream_id, &Message::ExitStatus { code: 127, signal: 0 })
        }
        pub fn write(&self, _stream_id: u32, _data: Vec<u8>) {}
        pub fn resize(&self, _stream_id: u32, _cols: u16, _rows: u16) {}
        pub fn signal(&self, _stream_id: u32, _signum: i32) {}
        pub fn kill_all(&self) {}
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use exec::{ExecSpec, Execs};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod no_exec {
    use super::*;

    /// No pipes exec on this platform: every open is refused.
    #[derive(Default)]
    pub struct Execs;

    pub struct ExecSpec {
        pub argv: Vec<String>,
        pub cwd: PathBuf,
        pub env: Vec<(String, String)>,
        pub stdin_open: bool,
        pub stdout_credit: u32,
        pub stderr_credit: u32,
    }

    impl Execs {
        pub fn open(&self, stream_id: u32, _spec: ExecSpec, sink: &FrameSink) -> io::Result<()> {
            let reason = "no exec on this platform".to_string();
            sink.send_urgent(stream_id, &Message::ExecAck { ok: false, reason })
        }
        pub fn stdin(&self, _stream_id: u32, _data: Vec<u8>) {}
        pub fn stdin_eof(&self, _stream_id: u32) {}
        pub fn credit(&self, _stream_id: u32, _port: u8, _bytes: u32) {}
        pub fn signal(&self, _stream_id: u32, _signum: i32) {}
        pub fn stop(&self) {}
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use no_exec::{ExecSpec, Execs};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use pty::SpawnSpec;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use agents::SpawnSpec;

/// Serves the host on `transport` until the host closes it. Returns `Ok` on a
/// clean close and the error on a broken stream or a protocol violation;
/// either way every agent and exec is killed and every proxied stream closed
/// first.
pub fn run_guest(transport: GuestTransport, config: GuestConfig) -> io::Result<()> {
    let started = Instant::now();
    let (mut reader, writer, closer) = transport.split()?;
    let sink = FrameSink::new(writer, closer);
    let streams = StreamTable::default();
    let agents = agents::Agents::default();
    let execs = Execs::default();

    // Without the shim agents have no network at all, which is the safe way
    // for it to fail; they still run.
    let shim = if config.devhub {
        None
    } else {
        proxy_shim::ProxyShim::start(config.proxy_bind, sink.clone(), streams.clone())
            .map_err(|err| eprintln!("agent-init: proxy shim on {} failed: {err}", config.proxy_bind))
            .ok()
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let accel = config.accel_socket.as_ref().and_then(|path| {
        match accel_broker::AccelBroker::start(path, sink.clone(), streams.clone()) {
            Ok(broker) => {
                agent_env.push((accel_broker::ACCEL_ENV.to_string(), path.display().to_string()));
                Some(broker)
            }
            Err(err) => {
                eprintln!("agent-init: accel socket {} failed: {err}", path.display());
                None
            }
        }
    });

    // Everything is up and nothing has run: a template may be taken now.
    let ready = if config.needs_seed() { sink.send(STREAM_CONTROL, &Message::TemplateReady) } else { Ok(()) };

    let mut decoder = FrameDecoder::new();
    let result = if let Err(err) = ready {
        Err(err)
    } else {
        serve_frames(&mut reader, &mut decoder, &sink, &streams, &agents, &execs, &config, &agent_env, started)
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(broker) = &accel {
        broker.stop();
    }
    // Whoever still waits to send is told the transport is gone.
    sink.close();
    execs.stop();
    result
}

/// Serves the host's frames until the transport ends: `Ok` on a clean
/// close. Behind the resume gate, agents, their input and mounts wait for a
/// seeded RNG. Every answer goes out on the sink's urgent lane, so this
/// reader never waits on the transport's writer; a host that stops reading
/// for [`mux::SINK_MAX_FRAMES`] frames ends the session.
#[allow(clippy::too_many_arguments)]
fn serve_frames(
    reader: &mut Box<dyn Read + Send>,
    decoder: &mut FrameDecoder,
    sink: &FrameSink,
    streams: &StreamTable,
    agents: &agents::Agents,
    execs: &Execs,
    config: &GuestConfig,
    agent_env: &[(String, String)],
    started: Instant,
) -> io::Result<()> {
    let mut resumed = !config.needs_seed();
    let mut gpu_ready = None;
    let mut pending = if config.devhub { BUILD_MOUNTS } else { &[] };
    // The host asked for the target disk back: this guest starts nothing any more.
    let mut released = false;
    loop {
        let frame = match read_frame(reader, decoder) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(()),
            Err(err) => return Err(err),
        };
        let stream_id = frame.stream_id;
        let ready = resumed && pending.is_empty() && !released;
        let blocked = if !resumed { NOT_RESUMED } else if released { RELEASED } else { NOT_MOUNTED };
        match frame.message {
            Message::ControlPing { seq } => {
                let uptime_ms = started.elapsed().as_millis() as u64;
                if let Err(err) = sink.send_urgent(STREAM_CONTROL, &Message::ControlPong { seq, uptime_ms }) {
                    return Err(err);
                }
            }
            // Applied before the next frame is read: nothing the host sends
            // after its seed runs on the template's RNG or clock. Each seed
            // decides the gate anew: a reseed that failed closes it again.
            Message::ResumeSeed { entropy, epoch_ns, generation } if stream_id == STREAM_CONTROL => {
                let (clock_ok, rng_ok) = (config.system.apply_resume_seed)(&entropy, epoch_ns);
                if config.needs_seed() {
                    resumed = rng_ok;
                }
                let ack = Message::ResumeAck { generation, clock_ok, rng_ok };
                if let Err(err) = sink.send_urgent(STREAM_CONTROL, &ack) {
                    return Err(err);
                }
            }
            Message::ClockSync { epoch_ns } => {
                (config.system.clock_sync)(epoch_ns);
            }
            probe @ (Message::ProbeGpu | Message::ProbePciGpu { .. }) => {
                let result = if !resumed {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, NOT_RESUMED))
                } else if stream_id != STREAM_CONTROL || !config.devhub || gpu_ready.is_some() || pending.len() != BUILD_MOUNTS.len() {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "unexpected GPU probe"))
                } else {
                    let result = if let Message::ProbePciGpu { vendor, device } = probe {
                        (config.system.probe_pci_gpu)(vendor, device)
                    } else {
                        (config.system.probe_gpu)()
                    };
                    gpu_ready = Some(result.is_ok());
                    result
                };
                let ack = match result {
                    Ok(()) => Message::GpuAck { ok: true, reason: String::new() },
                    Err(err) => Message::GpuAck { ok: false, reason: err.to_string() },
                };
                sink.send_urgent(stream_id, &ack)?;
            }
            Message::MountWorkspace { tag, target, read_only } => {
                let result = if !resumed {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, NOT_RESUMED))
                } else if !config.devhub {
                    (config.system.mount_workspace)(&tag, &target, read_only)
                } else if gpu_ready == Some(false) {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "GPU probe failed"))
                } else if stream_id == STREAM_CONTROL && pending.is_empty()
                    && (tag.as_str(), target.as_str(), read_only) == ("target", BUILD_TARGET, true)
                {
                    released = true;
                    (config.system.release_target)()
                } else if stream_id != STREAM_CONTROL || pending.first() != Some(&(tag.as_str(), target.as_str(), read_only)) {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "unexpected build mount or mount order"))
                } else {
                    let mount = || (config.system.mount_workspace)(&tag, &target, read_only);
                    let result = if pending.len() == BUILD_MOUNTS.len() {
                        (config.system.mount_target)().and_then(|()| mount()).and_then(|()| (config.system.mount_build_root)())
                    } else { mount() };
                    result.map(|()| pending = &pending[1..])
                };
                let ack = match result {
                    Ok(()) => Message::MountAck { ok: true, reason: String::new() },
                    Err(err) => Message::MountAck { ok: false, reason: err.to_string() },
                };
                if let Err(err) = sink.send_urgent(stream_id, &ack) {
                    return Err(err);
                }
            }
            Message::SpawnAgent { bin, .. } if !ready => {
                let text = format!("agent-init: cannot start {bin:?}: {blocked}\r\n");
                sink.send_urgent(stream_id, &Message::PtyOut { data: text.into_bytes() })?;
                sink.send_urgent(stream_id, &Message::ExitStatus { code: 126, signal: 0 })?;
            }
            Message::SpawnAgent { bin, args, env, cwd, cols, rows } => {
                let mut full_env = agent_env.to_vec();
                full_env.extend(env);
                let cwd = if cwd.is_empty() { config.default_cwd.clone() } else { PathBuf::from(cwd) };
                let spec = SpawnSpec { bin, args, env: full_env, cwd, cols, rows };
                #[cfg(target_os = "linux")]
                let spec = if config.devhub { inputs::with_inputs(spec) } else { spec };
                agents.spawn(stream_id, spec, sink)?;
            }
            // A reseed that failed closes the gate on running agents too.
            Message::PtyIn { .. } | Message::Resize { .. } | Message::Signal { .. } if !ready => {}
            Message::PtyIn { data } => agents.write(stream_id, data),
            Message::Resize { cols, rows } => agents.resize(stream_id, cols, rows),
            Message::Signal { signum } => agents.signal(stream_id, signum),
            Message::ExecOpen { .. } if !ready => {
                sink.send_urgent(stream_id, &Message::ExecAck { ok: false, reason: blocked.to_string() })?;
            }
            Message::ExecOpen { argv, cwd, env, stdin_open, stdout_credit, stderr_credit } => {
                let mut full_env = agent_env.to_vec();
                full_env.extend(env);
                let cwd = if cwd.is_empty() { config.default_cwd.clone() } else { PathBuf::from(cwd) };
                let spec = ExecSpec { argv, cwd, env: full_env, stdin_open, stdout_credit, stderr_credit };
                execs.open(stream_id, spec, sink)?;
            }
            Message::ExecStdin { .. } | Message::ExecStdinEof | Message::ExecSignal { .. } if !ready => {}
            Message::ExecStdin { data } => execs.stdin(stream_id, data),
            Message::ExecStdinEof => execs.stdin_eof(stream_id),
            Message::ExecCredit { port, bytes } => execs.credit(stream_id, port, bytes),
            Message::ExecSignal { signum } => execs.signal(stream_id, signum),
            Message::ProxyConnectAck { ok, reason } => {
                streams.deliver(stream_id, ProxyEvent::Ack { ok, reason })
            }
            Message::ProxyData { data } => streams.deliver(stream_id, ProxyEvent::Data(data)),
            Message::ProxyClose => streams.deliver(stream_id, ProxyEvent::Close),
            Message::AccelEvent(kind) => {
                // Never waits on a shim; a run whose shim stopped reading is
                // cut off and cancelled on the host.
                if !streams.deliver_accel(stream_id, kind) {
                    if let Err(err) = sink.send_urgent(stream_id, &Message::AccelCancel) {
                        return Err(err);
                    }
                }
            }
            // Guest-to-host messages, and a seed off the control stream, have
            // no meaning in this direction.
            Message::ControlPong { .. }
            | Message::PtyOut { .. }
            | Message::ExitStatus { .. }
            | Message::ProxyConnect { .. }
            | Message::SurfaceFrame { .. }
            | Message::TemplateReady
            | Message::ResumeSeed { .. }
            | Message::ResumeAck { .. }
            | Message::GpuAck { .. }
            | Message::MountAck { .. }
            | Message::AccelOpen(_)
            | Message::AccelCredit { .. }
            | Message::AccelCancel
            | Message::ExecAck { .. }
            | Message::ExecOut { .. }
            | Message::ExecEof { .. }
            | Message::ExecExit { .. } => {}
        }
    }
}

//! The guest loop against a scripted host over loopback TCP: no kernel, no
//! VM, the real PTY and the real proxy shim.

use crate::accel_shim::{
    build_open, external_ignore_cfg, operand_targets, path_operands, resolve_locale, run_session, Outcome,
    ShimTool, StdioKind, Workspace,
};
use crate::{run_guest, GuestConfig, GuestSystem, GuestTransport, NOT_RESUMED};
use makepad_agent_vm_proto::io::{read_frame, write_frame};
use makepad_agent_vm_proto::{
    AccelEventKind, AccelOpen, AccelTarget, Frame, FrameDecoder, Message, EXEC_STDIN_WINDOW, MAX_DATA_CHUNK, SIGKILL,
    SIGTERM, STREAM_ACCEL_BASE, STREAM_CONTROL, STREAM_EXEC_BASE, STREAM_PTY, STREAM_SURFACE, SURFACE_FORMAT_RGBA8888,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver};
use std::thread::JoinHandle;
use std::time::Duration;

/// A failing test must end, not hang: the longest any step may take.
const STEP: Duration = Duration::from_secs(20);

/// The host's end: frames the guest sent arrive on a channel.
struct ScriptedHost {
    writer: TcpStream,
    frames: Receiver<Frame>,
    guest: Option<JoinHandle<std::io::Result<()>>>,
}

impl ScriptedHost {
    fn start(config: GuestConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let guest = std::thread::spawn(move || {
            run_guest(GuestTransport::connect_tcp(addr).unwrap(), config)
        });
        let (stream, _) = listener.accept().unwrap();
        let mut reader = stream.try_clone().unwrap();
        let (tx, frames) = channel();
        std::thread::spawn(move || {
            let mut decoder = FrameDecoder::new();
            while let Ok(Some(frame)) = read_frame(&mut reader, &mut decoder) {
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        Self { writer: stream, frames, guest: Some(guest) }
    }

    fn send(&mut self, stream_id: u32, message: Message) {
        write_frame(&mut self.writer, stream_id, &message).unwrap();
    }

    fn next(&self) -> Frame {
        self.frames.recv_timeout(STEP).expect("a frame from the guest")
    }

    /// Collects the PTY output on `stream_id` until its `ExitStatus`.
    fn run_to_exit(&self, stream_id: u32) -> (String, i32, i32) {
        let mut out = Vec::new();
        loop {
            let frame = self.next();
            if frame.stream_id != stream_id {
                continue;
            }
            match frame.message {
                Message::PtyOut { data } => out.extend(data),
                Message::ExitStatus { code, signal } => {
                    return (String::from_utf8_lossy(&out).into_owned(), code, signal)
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// Collects PTY output on `stream_id` until it contains `needle`.
    fn output_until(&self, stream_id: u32, needle: &str) -> String {
        let mut out = String::new();
        while !out.contains(needle) {
            let frame = self.next();
            if frame.stream_id != stream_id {
                continue;
            }
            match frame.message {
                Message::PtyOut { data } => out.push_str(&String::from_utf8_lossy(&data)),
                other => panic!("unexpected {other:?} while waiting for {needle:?}; got {out:?}"),
            }
        }
        out
    }

    /// Closes the transport and waits for the guest loop to end cleanly.
    fn finish(mut self) {
        self.writer.shutdown(std::net::Shutdown::Both).unwrap();
        let result = self.guest.take().unwrap().join().expect("guest thread");
        assert!(result.is_ok(), "guest loop ended with {result:?}");
    }
}

fn sh(script: &str) -> Message {
    Message::SpawnAgent {
        bin: "/bin/sh".to_string(),
        args: vec!["-c".to_string(), script.to_string()],
        env: vec![("AGENT_TEST_VAR".to_string(), "from-host".to_string())],
        cwd: String::new(),
        cols: 80,
        rows: 24,
    }
}

#[test]
fn ping_spawn_input_resize_signal_and_exit() {
    let mut host = ScriptedHost::start(GuestConfig::local());

    host.send(STREAM_CONTROL, Message::ControlPing { seq: 41 });
    let pong = host.next();
    assert_eq!(pong.stream_id, STREAM_CONTROL);
    assert!(matches!(pong.message, Message::ControlPong { seq: 41, .. }), "{pong:?}");

    // Output and exit code; the environment is the configured one plus the
    // host's and the proxy's, never the test process's own.
    std::env::set_var("AGENT_TEST_LEAK", "host-secret");
    host.send(
        STREAM_PTY,
        sh("printf 'hello %s %s [%s]' \"$AGENT_TEST_VAR\" \"$HTTPS_PROXY\" \"$AGENT_TEST_LEAK\"; exit 3"),
    );
    let (out, code, signal) = host.run_to_exit(STREAM_PTY);
    assert!(out.contains("hello from-host http://127.0.0.1:"), "environment reached the agent: {out:?}");
    assert!(out.contains("[]"), "the init's own environment must not leak: {out:?}");
    assert_eq!((code, signal), (3, 0), "exit code");

    // Typed input reaches the agent; a resize reaches its terminal.
    host.send(STREAM_PTY, sh("stty -echo; printf ready; read line; printf 'got:%s:' \"$line\"; stty size"));
    host.output_until(STREAM_PTY, "ready");
    host.send(STREAM_PTY, Message::Resize { cols: 101, rows: 37 });
    host.send(STREAM_PTY, Message::PtyIn { data: b"abc\n".to_vec() });
    let (out, code, _) = host.run_to_exit(STREAM_PTY);
    assert!(out.contains("got:abc:"), "typed input: {out:?}");
    assert!(out.contains("37 101"), "resized terminal: {out:?}");
    assert_eq!(code, 0);

    // A signal ends a long-running agent and is reported as one.
    host.send(STREAM_PTY, sh("printf started; exec sleep 600"));
    host.output_until(STREAM_PTY, "started");
    host.send(STREAM_PTY, Message::Signal { signum: SIGTERM });
    let (_, code, signal) = host.run_to_exit(STREAM_PTY);
    assert_eq!((code, signal), (128 + SIGTERM, SIGTERM), "signalled exit");

    // A program that does not exist is an exit report, not a hang.
    host.send(
        7,
        Message::SpawnAgent {
            bin: "/nonexistent/agent".to_string(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: String::new(),
            cols: 80,
            rows: 24,
        },
    );
    let (out, code, _) = host.run_to_exit(7);
    assert!(out.contains("cannot start"), "spawn failure text: {out:?}");
    assert_eq!(code, 127);

    host.finish();
}

/// Reads from `stream` until `needle` shows up.
fn read_until(stream: &mut TcpStream, needle: &[u8]) -> Vec<u8> {
    stream.set_read_timeout(Some(STEP)).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    while !out.windows(needle.len()).any(|w| w == needle) {
        let n = stream.read(&mut buf).expect("read before the step limit");
        assert!(n > 0, "stream ended before {:?}; got {:?}", String::from_utf8_lossy(needle), String::from_utf8_lossy(&out));
        out.extend_from_slice(&buf[..n]);
    }
    out
}

#[test]
fn proxy_shim_tunnels_connect_and_plain_requests_to_the_host() {
    let mut host = ScriptedHost::start(GuestConfig::local());

    // The agent's environment names the shim.
    host.send(STREAM_PTY, sh("printf '%s' \"$HTTP_PROXY\""));
    let (out, _, _) = host.run_to_exit(STREAM_PTY);
    let shim_addr = out.trim().strip_prefix("http://").expect("proxy url").to_string();

    // CONNECT, allowed: 200, then bytes both ways, then the host's close.
    let mut client = TcpStream::connect(&shim_addr).unwrap();
    client.write_all(b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\r\n").unwrap();
    let connect = host.next();
    assert_eq!(
        connect.message,
        Message::ProxyConnect { host: "api.example.com".to_string(), port: 443 }
    );
    let id = connect.stream_id;
    host.send(id, Message::ProxyConnectAck { ok: true, reason: String::new() });
    read_until(&mut client, b"200 Connection Established\r\n\r\n");
    client.write_all(b"client-hello").unwrap();
    let data = host.next();
    assert_eq!((data.stream_id, data.message), (id, Message::ProxyData { data: b"client-hello".to_vec() }));
    host.send(id, Message::ProxyData { data: b"server-hello".to_vec() });
    read_until(&mut client, b"server-hello");
    host.send(id, Message::ProxyClose);
    let mut tail = Vec::new();
    client.read_to_end(&mut tail).unwrap();
    assert!(tail.is_empty(), "end-of-file after the host's close");
    drop(client);
    let close = host.next();
    assert_eq!((close.stream_id, close.message), (id, Message::ProxyClose));

    // CONNECT, denied: 403 with the host's reason.
    let mut client = TcpStream::connect(&shim_addr).unwrap();
    client.write_all(b"CONNECT evil.example.net:443 HTTP/1.1\r\n\r\n").unwrap();
    let connect = host.next();
    assert_eq!(
        connect.message,
        Message::ProxyConnect { host: "evil.example.net".to_string(), port: 443 }
    );
    assert_ne!(connect.stream_id, id, "a new stream id");
    host.send(connect.stream_id, Message::ProxyConnectAck { ok: false, reason: "not on the allow-list".to_string() });
    let denied = read_until(&mut client, b"not on the allow-list");
    assert!(denied.starts_with(b"HTTP/1.1 403 Forbidden\r\n"), "{:?}", String::from_utf8_lossy(&denied));

    // A plain request: the head arrives rewritten for the origin.
    let mut client = TcpStream::connect(&shim_addr).unwrap();
    client.write_all(b"GET http://plain.example.org/x HTTP/1.1\r\nHost: plain.example.org\r\nProxy-Connection: keep-alive\r\n\r\n").unwrap();
    let connect = host.next();
    assert_eq!(
        connect.message,
        Message::ProxyConnect { host: "plain.example.org".to_string(), port: 80 }
    );
    host.send(connect.stream_id, Message::ProxyConnectAck { ok: true, reason: String::new() });
    let head = host.next();
    assert_eq!(
        head.message,
        Message::ProxyData {
            data: b"GET /x HTTP/1.1\r\nHost: plain.example.org\r\nConnection: close\r\n\r\n".to_vec()
        }
    );
    host.send(connect.stream_id, Message::ProxyData { data: b"HTTP/1.1 204 No Content\r\n\r\n".to_vec() });
    host.send(connect.stream_id, Message::ProxyClose);
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    assert_eq!(response, b"HTTP/1.1 204 No Content\r\n\r\n");

    // Not a proxy request at all.
    let mut client = TcpStream::connect(&shim_addr).unwrap();
    client.write_all(b"GET /local HTTP/1.1\r\n\r\n").unwrap();
    let bad = read_until(&mut client, b"\r\n\r\n");
    assert!(bad.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));

    host.finish();
}

#[test]
fn surface_socket_relays_valid_frames_only() {
    let socket = std::env::temp_dir().join(format!("agent-vm-surface-test-{}.sock", std::process::id()));
    let mut config = GuestConfig::local();
    config.surface_socket = Some(socket.clone());
    let mut host = ScriptedHost::start(config);

    // The relay is up once the guest answers a ping sent after it started.
    host.send(STREAM_CONTROL, Message::ControlPing { seq: 1 });
    host.next();

    let good = Message::SurfaceFrame {
        width: 2,
        height: 1,
        stride: 8,
        format: SURFACE_FORMAT_RGBA8888,
        pixels: vec![255, 0, 0, 255, 0, 255, 0, 255],
    };
    let mut client = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    write_frame(&mut client, 0, &good).unwrap();
    let relayed = host.next();
    assert_eq!((relayed.stream_id, relayed.message), (STREAM_SURFACE, good.clone()));

    // Pixels shorter than the size they claim: dropped, connection closed.
    let short = Message::SurfaceFrame {
        width: 64,
        height: 64,
        stride: 256,
        format: SURFACE_FORMAT_RGBA8888,
        pixels: vec![0; 16],
    };
    write_frame(&mut client, 0, &short).unwrap();
    let mut rest = Vec::new();
    client.set_read_timeout(Some(STEP)).unwrap();
    assert_eq!(client.read_to_end(&mut rest).unwrap(), 0, "the relay hangs up on a bad frame");

    // The relay still serves the next client; nothing of the bad frame came.
    let mut client = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    write_frame(&mut client, 0, &good).unwrap();
    let relayed = host.next();
    assert_eq!((relayed.stream_id, relayed.message), (STREAM_SURFACE, good));

    host.finish();
    assert!(!socket.exists(), "the socket is removed when the guest loop ends");
}

static MOUNTS: Mutex<Vec<(String, String, bool)>> = Mutex::new(Vec::new());
static SEEDED_EPOCHS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static SYNCED_CLOCK: AtomicU64 = AtomicU64::new(0);

/// A guest kernel that records what the init asked of it.
fn recording_system() -> GuestSystem {
    GuestSystem {
        apply_resume_seed: |entropy, epoch_ns| {
            SEEDED_EPOCHS.lock().unwrap().push(epoch_ns);
            (epoch_ns != 0, entropy.iter().any(|b| *b != 0))
        },
        clock_sync: |epoch_ns| {
            SYNCED_CLOCK.store(epoch_ns, Ordering::SeqCst);
            true
        },
        mount_workspace: |tag, target, read_only| {
            if tag == "missing" {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no such virtio-fs tag"));
            }
            MOUNTS.lock().unwrap().push((tag.to_string(), target.to_string(), read_only));
            Ok(())
        },
        ..GuestSystem::host()
    }
}

fn mount(tag: &str, read_only: bool) -> Message {
    Message::MountWorkspace { tag: tag.to_string(), target: "/workspace".to_string(), read_only }
}

#[test]
fn build_overlay_requires_guest_ram_and_a_read_only_source() {
    use crate::boot_probe::check_build_lower;
    let valid = "tmpfs /run tmpfs rw,relatime 0 0
workspace /run/devhub/base virtiofs ro,relatime 0 0
";
    check_build_lower(valid).unwrap();
    for invalid in [valid.replace("tmpfs rw", "tmpfs ro"), valid.replace("tmpfs", "ext4"),
        valid.replace("virtiofs ro", "virtiofs rw"), valid.replace("workspace", "lease"),
        valid.replace("devhub/base", "devhub/other"), format!("{valid}other /src tmpfs rw 0 0
")] {
        assert!(check_build_lower(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn devhub_requires_seed_private_disk_read_only_source_then_writable_lease() {
    static STEP_INDEX: AtomicU64 = AtomicU64::new(0);
    let mut config = GuestConfig::devhub();
    assert_eq!(config.default_cwd, std::path::Path::new("/src"));
    assert!(!config.enable_remote_bridge && config.accel_socket.is_none() && config.surface_socket.is_none());
    config.default_cwd = std::env::current_dir().unwrap();
    config.system = GuestSystem {
        apply_resume_seed: |entropy, _| (true, entropy[0] != 0),
        probe_gpu: || {
            assert_eq!(STEP_INDEX.load(Ordering::SeqCst), 0);
            Ok(())
        },
        mount_target: || match STEP_INDEX.fetch_add(1, Ordering::SeqCst) {
            0 => Err(std::io::Error::other("cannot mount /dev/vdb on /target")),
            1 | 4 => Ok(()),
            n => panic!("unexpected disk mount at step {n}"),
        },
        mount_workspace: |tag, target, read_only| {
            let step = STEP_INDEX.fetch_add(1, Ordering::SeqCst);
            assert!(matches!((step, tag, target, read_only), (2 | 5, "workspace", "/run/devhub/base", true) | (7, "lease", "/lease", false)));
            Ok(())
        },
        mount_build_root: || match STEP_INDEX.fetch_add(1, Ordering::SeqCst) {
            3 => Err(std::io::Error::other("cannot mount private overlay")),
            6 => Ok(()),
            n => panic!("unexpected overlay mount at step {n}"),
        },
        release_target: || match STEP_INDEX.fetch_add(1, Ordering::SeqCst) {
            8 => Err(std::io::Error::other("target busy")),
            9 => Ok(()),
            n => panic!("unexpected release at step {n}"),
        },
        ..GuestSystem::host()
    };
    let mut host = ScriptedHost::start(config);
    let source = Message::MountWorkspace { tag: "workspace".into(), target: "/run/devhub/base".into(), read_only: true };
    let release = Message::MountWorkspace { tag: "target".into(), target: "/target".into(), read_only: true };
    let lease = Message::MountWorkspace { tag: "lease".into(), target: "/lease".into(), read_only: false };
    assert_eq!(host.next().message, Message::TemplateReady);
    host.send(STREAM_CONTROL, source.clone());
    assert_eq!(host.next().message, Message::MountAck { ok: false, reason: NOT_RESUMED.into() });
    host.send(STREAM_CONTROL, Message::ProbeGpu);
    assert_eq!(host.next().message, Message::GpuAck { ok: false, reason: NOT_RESUMED.into() });
    for generation in [0u64, 1] {
        host.send(STREAM_CONTROL, Message::ResumeSeed { entropy: [generation as u8; 64], epoch_ns: 1, generation });
        assert_eq!(host.next().message, Message::ResumeAck { generation, clock_ok: true, rng_ok: generation == 1 });
        if generation == 0 {
            host.send(STREAM_CONTROL, source.clone());
            assert_eq!(host.next().message, Message::MountAck { ok: false, reason: NOT_RESUMED.into() });
        }
    }
    for (stream, expected) in [(STREAM_PTY, false), (STREAM_CONTROL, true), (STREAM_CONTROL, false)] {
        host.send(stream, Message::ProbeGpu);
        assert!(matches!(host.next().message, Message::GpuAck { ok, .. } if ok == expected));
    }
    for msg in [mount("workspace", false), lease.clone(),
        Message::MountWorkspace { tag: "workspace".into(), target: "/src".into(), read_only: false },
        Message::MountWorkspace { tag: "workspace".into(), target: "/src".into(), read_only: true },
        Message::MountWorkspace { tag: "workspace".into(), target: "/run/devhub/base".into(), read_only: false }] {
        host.send(STREAM_CONTROL, msg);
        assert!(matches!(host.next().message, Message::MountAck { ok: false, .. }));
    }
    host.send(STREAM_PTY, source.clone());
    assert!(matches!(host.next().message, Message::MountAck { ok: false, .. }));
    assert_eq!(STEP_INDEX.load(Ordering::SeqCst), 0);
    host.send(STREAM_CONTROL, source.clone());
    assert!(matches!(host.next().message, Message::MountAck { ok: false, reason } if reason.contains("/dev/vdb")));
    host.send(STREAM_PTY, sh("printf blocked"));
    let (out, code, _) = host.run_to_exit(STREAM_PTY);
    assert_eq!(code, 126);
    assert!(out.contains(crate::NOT_MOUNTED));
    host.send(STREAM_CONTROL, source.clone());
    assert!(matches!(host.next().message, Message::MountAck { ok: false, reason } if reason.contains("overlay")));
    host.send(STREAM_CONTROL, lease.clone());
    assert!(matches!(host.next().message, Message::MountAck { ok: false, .. }));
    host.send(STREAM_EXEC_BASE, exec_open("true", false));
    assert_eq!(host.next().message, Message::ExecAck { ok: false, reason: crate::NOT_MOUNTED.into() });
    host.send(STREAM_CONTROL, source);
    assert_eq!(host.next().message, Message::MountAck { ok: true, reason: String::new() });
    host.send(STREAM_CONTROL, release.clone());
    assert!(matches!(host.next().message, Message::MountAck { ok: false, .. }), "a mount is still missing");
    host.send(STREAM_EXEC_BASE, exec_open("true", false));
    assert_eq!(host.next().message, Message::ExecAck { ok: false, reason: crate::NOT_MOUNTED.into() });
    host.send(STREAM_CONTROL, lease.clone());
    assert_eq!(host.next().message, Message::MountAck { ok: true, reason: String::new() });
    host.send(STREAM_CONTROL, lease);
    assert!(matches!(host.next().message, Message::MountAck { ok: false, .. }));
    host.send(STREAM_PTY, sh("printf '%s' \"$HOME,$CARGO_HOME,$CARGO_TARGET_DIR,$TMPDIR,$HTTP_PROXY\""));
    let (out, code, _) = host.run_to_exit(STREAM_PTY);
    assert_eq!((code, out.as_str()), (0, "/tmp,/target/cargo-home,/target/build,/target/tmp,"));
    assert_eq!(STEP_INDEX.load(Ordering::SeqCst), 8);
    host.send(STREAM_PTY, release.clone());
    assert!(matches!(host.next().message, Message::MountAck { ok: false, .. }), "only on the control stream");
    // Given back once, even in vain, the disk serves no further command.
    for ok in [false, true] {
        host.send(STREAM_CONTROL, release.clone());
        assert!(matches!(host.next().message, Message::MountAck { ok: done, .. } if done == ok));
        host.send(STREAM_PTY, sh("printf late"));
        let (out, code, _) = host.run_to_exit(STREAM_PTY);
        assert!(code == 126 && out.contains(crate::RELEASED));
    }
    host.finish();
}

/// The host's request, a worker that serves it, the socket to PID 1 and PID 1's own steps. Only the
/// mount and the process table are stand-ins: no test may end processes it did not start.
#[test]
fn pid_1_ends_the_guests_processes_and_answers_the_worker_that_asked() {
    use crate::release;
    use std::os::unix::net::UnixStream;
    let proc = std::env::temp_dir().join(format!("agent-vm-release-{}", std::process::id()));
    let table = |pid: i32| {
        std::fs::create_dir_all(proc.join(pid.to_string())).unwrap();
        std::fs::write(proc.join(pid.to_string()).join("stat"), format!("{pid} (x) S 1 1 1 0 -1 4194304 0")).unwrap();
    };
    let worker = std::process::id() as i32;
    for pid in [1, worker] { table(pid); }
    let mut config = GuestConfig::devhub();
    config.default_cwd = std::env::current_dir().unwrap();
    config.system = GuestSystem {
        apply_resume_seed: |_, _| (true, true),
        mount_target: || Ok(()),
        mount_build_root: || Ok(()),
        mount_workspace: |_, _, _| Ok(()),
        release_target: release::request,
        ..GuestSystem::host()
    };
    let mut host = ScriptedHost::start(config);
    assert_eq!(host.next().message, Message::TemplateReady);
    host.send(STREAM_CONTROL, Message::ResumeSeed { entropy: [1; 64], epoch_ns: 1, generation: 1 });
    assert!(matches!(host.next().message, Message::ResumeAck { rng_ok: true, .. }));
    for &(tag, target, read_only) in makepad_agent_vm_proto::BUILD_MOUNTS {
        host.send(STREAM_CONTROL, Message::MountWorkspace { tag: tag.into(), target: target.into(), read_only });
        assert_eq!(host.next().message, Message::MountAck { ok: true, reason: String::new() });
    }
    host.send(STREAM_PTY, sh("echo pid=$$.; exec sleep 60"));
    let out = host.output_until(STREAM_PTY, ".");
    let stray: i32 = out.split_once("pid=").unwrap().1.split_once('.').unwrap().0.parse().unwrap();
    table(stray);

    let release = Message::MountWorkspace { tag: "target".into(), target: "/target".into(), read_only: true };
    host.send(STREAM_CONTROL, release.clone());
    assert!(matches!(host.next().message, Message::MountAck { ok: false, reason } if reason.contains("no PID 1")));
    let (ours, theirs) = UnixStream::pair().unwrap();
    let worker_end = theirs.try_clone().unwrap();
    release::connect(theirs).unwrap();
    assert!(release::connect(UnixStream::pair().unwrap().0).is_err());
    let init = {
        let proc = proc.clone();
        std::thread::spawn(move || {
            let (mut killed, mut mounts) = (Vec::new(), 0);
            release::serve(ours, || release::release(|| release::strays(&proc, worker), |pid| {
                killed.push(pid);
                crate::sys::signal_group(pid, makepad_agent_vm_proto::SIGKILL)?;
                std::fs::remove_dir_all(proc.join(pid.to_string()))
            }, || {
                mounts += 1;
                match mounts {
                    1 => Err(std::io::Error::from_raw_os_error(16)),
                    2 => Err(std::io::Error::other("a write was lost")),
                    _ => Ok(()),
                }
            }));
            (killed, mounts)
        })
    };
    // The guest's program ends, and the worker is still there to say so.
    let (mut exit, mut answer) = (None, None);
    host.send(STREAM_CONTROL, release.clone());
    while exit.is_none() || answer.is_none() {
        match host.next().message {
            Message::ExitStatus { signal, .. } => exit = Some(signal),
            Message::MountAck { ok, reason } => answer = Some((ok, reason)),
            Message::PtyOut { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!((exit, answer), (Some(makepad_agent_vm_proto::SIGKILL), Some((false, "PID 1: a write was lost".into()))));
    host.send(STREAM_CONTROL, release);
    assert_eq!(host.next().message, Message::MountAck { ok: true, reason: String::new() });
    host.finish();
    worker_end.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(init.join().unwrap(), (vec![stray], 3));
    std::fs::remove_dir_all(proc).unwrap();
}

#[test]
fn devhub_pci_gpu_is_checked_once_on_control_before_the_first_mount() {
    let mut config = GuestConfig::devhub();
    config.system = GuestSystem {
        apply_resume_seed: |_, _| (true, true),
        probe_pci_gpu: |vendor, device| match (vendor, device) {
            (0x1234, 0xabcd) => Ok(()),
            _ => Err(std::io::Error::other("wrong GPU")),
        },
        probe_gpu: || panic!("a second probe must not run"),
        mount_target: || Ok(()),
        mount_build_root: || Ok(()),
        mount_workspace: |_, _, _| Ok(()),
        ..GuestSystem::host()
    };
    let probe = |device| Message::ProbePciGpu { vendor: 0x1234, device };
    let source = Message::MountWorkspace { tag: "workspace".into(), target: "/run/devhub/base".into(), read_only: true };
    for device in [Some(0xabcd), Some(0xabce), None] {
        let mut host = ScriptedHost::start(config.clone());
        assert_eq!(host.next().message, Message::TemplateReady);
        host.send(STREAM_CONTROL, probe(0xabcd));
        assert_eq!(host.next().message, Message::GpuAck { ok: false, reason: NOT_RESUMED.into() });
        host.send(STREAM_CONTROL, Message::ResumeSeed { entropy: [1; 64], epoch_ns: 1, generation: 1 });
        assert_eq!(host.next().message, Message::ResumeAck { generation: 1, clock_ok: true, rng_ok: true });
        host.send(STREAM_PTY, probe(0xabcd));
        assert!(matches!(host.next(), Frame { stream_id: STREAM_PTY, message: Message::GpuAck { ok: false, .. } }));
        if let Some(id) = device {
            host.send(STREAM_CONTROL, probe(id));
            let ok = id == 0xabcd;
            let reason = if ok { String::new() } else { "wrong GPU".into() };
            assert_eq!(host.next(), Frame { stream_id: STREAM_CONTROL, message: Message::GpuAck { ok, reason } });
            host.send(STREAM_CONTROL, Message::ProbeGpu);
            assert!(matches!(host.next().message, Message::GpuAck { ok: false, .. }));
        }
        host.send(STREAM_CONTROL, source.clone());
        assert!(matches!(host.next().message, Message::MountAck { ok, .. } if ok == (device != Some(0xabce))));
        host.send(STREAM_CONTROL, probe(0xabcd));
        assert!(matches!(host.next().message, Message::GpuAck { ok: false, .. }));
        host.finish();
    }
}

#[test]
fn resume_gate_orders_seed_ack_mount_and_clock_sync() {
    let mut config = GuestConfig::local();
    config.resume_gate = true;
    config.system = recording_system();
    let mut host = ScriptedHost::start(config);

    // A template is announced before anything else.
    let ready = host.next();
    assert_eq!((ready.stream_id, ready.message), (STREAM_CONTROL, Message::TemplateReady));

    // Before a seed: no agent starts and nothing is mounted.
    host.send(STREAM_PTY, sh("printf should-not-run"));
    let (out, code, _) = host.run_to_exit(STREAM_PTY);
    assert!(out.contains(NOT_RESUMED) && !out.contains("should-not-run"), "{out:?}");
    assert_eq!(code, 126);
    host.send(STREAM_CONTROL, mount("workspace", false));
    assert_eq!(host.next().message, Message::MountAck { ok: false, reason: NOT_RESUMED.to_string() });

    // An all-zero seed seeds nothing: rng_ok is false and the gate holds.
    host.send(STREAM_CONTROL, Message::ResumeSeed { entropy: [0; 64], epoch_ns: 5, generation: 1 });
    assert_eq!(host.next().message, Message::ResumeAck { generation: 1, clock_ok: true, rng_ok: false });
    host.send(STREAM_CONTROL, mount("workspace", false));
    assert!(matches!(host.next().message, Message::MountAck { ok: false, .. }));

    // A real seed, with a mount pipelined right behind it: the seed is
    // applied and acknowledged before the mount is even read.
    let epoch_ns = 1_765_000_000_000_000_000;
    host.send(STREAM_CONTROL, Message::ResumeSeed { entropy: [7; 64], epoch_ns, generation: 2 });
    host.send(STREAM_CONTROL, mount("workspace", true));
    let ack = host.next();
    assert_eq!((ack.stream_id, ack.message), (STREAM_CONTROL, Message::ResumeAck { generation: 2, clock_ok: true, rng_ok: true }));
    assert_eq!(host.next().message, Message::MountAck { ok: true, reason: String::new() });
    assert_eq!(*MOUNTS.lock().unwrap(), [("workspace".to_string(), "/workspace".to_string(), true)]);
    assert_eq!(*SEEDED_EPOCHS.lock().unwrap(), [5, epoch_ns]);
    // A failed mount says why.
    host.send(STREAM_CONTROL, mount("missing", false));
    assert!(matches!(host.next().message, Message::MountAck { ok: false, reason } if reason.contains("no such virtio-fs tag")));

    // ClockSync has no answer; a ping behind it proves it was applied first.
    host.send(STREAM_CONTROL, Message::ClockSync { epoch_ns: epoch_ns + 5 });
    host.send(STREAM_CONTROL, Message::ControlPing { seq: 3 });
    assert!(matches!(host.next().message, Message::ControlPong { seq: 3, .. }));
    assert_eq!(SYNCED_CLOCK.load(Ordering::SeqCst), epoch_ns + 5);

    // Agents run now; one stays, waiting for a line.
    host.send(STREAM_PTY, sh("printf resumed"));
    let (out, code, _) = host.run_to_exit(STREAM_PTY);
    assert!(out.contains("resumed"), "{out:?}");
    assert_eq!(code, 0);
    const LINE: u32 = 3;
    host.send(LINE, sh("printf ready; read line; printf \"got:%s\" \"$line\""));
    host.output_until(LINE, "ready");

    // A seed off the control stream is no seed: no ack, nothing applied.
    host.send(STREAM_PTY, Message::ResumeSeed { entropy: [0; 64], epoch_ns: 9, generation: 3 });
    assert_quiet(&mut host, 4);
    // Each seed decides the gate anew: a reseed that fails closes it, on a
    // running agent's input, size and signals too.
    host.send(STREAM_CONTROL, Message::ResumeSeed { entropy: [0; 64], epoch_ns: 11, generation: 4 });
    assert_eq!(host.next().message, Message::ResumeAck { generation: 4, clock_ok: true, rng_ok: false });
    host.send(LINE, Message::PtyIn { data: b"early\n".to_vec() });
    host.send(LINE, Message::Resize { cols: 10, rows: 5 });
    host.send(LINE, Message::Signal { signum: SIGTERM });
    host.send(STREAM_CONTROL, mount("workspace", false));
    assert_eq!(host.next().message, Message::MountAck { ok: false, reason: NOT_RESUMED.to_string() });
    host.send(STREAM_PTY, sh("printf should-not-run"));
    let (out, code, _) = host.run_to_exit(STREAM_PTY);
    assert!(out.contains(NOT_RESUMED) && code == 126, "{out:?}");
    host.send(STREAM_CONTROL, Message::ResumeSeed { entropy: [9; 64], epoch_ns: 12, generation: 5 });
    assert!(matches!(host.next().message, Message::ResumeAck { generation: 5, rng_ok: true, .. }));
    host.send(STREAM_CONTROL, mount("workspace", false));
    assert_eq!(host.next().message, Message::MountAck { ok: true, reason: String::new() });
    assert_eq!(*SEEDED_EPOCHS.lock().unwrap(), [5, epoch_ns, 11, 12]);
    host.send(LINE, Message::PtyIn { data: b"late\n".to_vec() });
    let (out, code, _) = host.run_to_exit(LINE);
    assert!(out.contains("got:late") && !out.contains("early") && code == 0, "nothing reached it while closed: {out:?}");
    host.finish();

    // Without the gate (vsock hosts) nothing is announced: the first frame
    // is the answer to the host's own ping.
    let mut host = ScriptedHost::start(GuestConfig::local());
    host.send(STREAM_CONTROL, Message::ControlPing { seq: 1 });
    assert!(matches!(host.next().message, Message::ControlPong { seq: 1, .. }));
    host.finish();
}

fn accel_open(args: &[&str]) -> Message {
    Message::AccelOpen(AccelOpen {
        tool: 1,
        cwd_ino: 1,
        args: args.iter().map(|a| a.to_string()).collect(),
        targets: Vec::new(),
        stdin_is_tty: false,
        stdout_is_tty: false,
        stdin_is_pipe_or_file: false,
        locale: "C.UTF-8".to_string(),
        has_external_ignore_cfg: false,
        initial_credit: 4096,
    })
}

fn shim_next(shim: &mut UnixStream, decoder: &mut FrameDecoder) -> Option<Message> {
    read_frame(shim, decoder).expect("a frame or end of file").map(|f| f.message)
}

/// A ping answered next proves no other frame (a stray cancel) came first.
fn assert_quiet(host: &mut ScriptedHost, seq: u64) {
    host.send(STREAM_CONTROL, Message::ControlPing { seq });
    let frame = host.next();
    assert!(matches!(frame.message, Message::ControlPong { seq: s, .. } if s == seq), "unexpected {frame:?}");
}

#[test]
fn accel_broker_relays_runs_credit_and_cancels_on_disconnect() {
    let socket = std::env::temp_dir().join(format!("agent-vm-accel-test-{}.sock", std::process::id()));
    let mut config = GuestConfig::local();
    config.accel_socket = Some(socket.clone());
    let mut host = ScriptedHost::start(config);
    // Agents learn where the broker is.
    host.send(STREAM_PTY, sh("printf '%s' \"$MAKEPAD_AGENT_VM_ACCEL\""));
    assert_eq!(host.run_to_exit(STREAM_PTY).0, socket.display().to_string());

    let connect = || {
        let shim = UnixStream::connect(&socket).unwrap();
        shim.set_read_timeout(Some(STEP)).unwrap();
        shim
    };
    // A whole run: open, output, credit, done.
    let mut shim = connect();
    let mut decoder = FrameDecoder::new();
    write_frame(&mut shim, 0, &accel_open(&["-n", "fn main"])).unwrap();
    let open = host.next();
    assert_eq!(open.message, accel_open(&["-n", "fn main"]));
    let id = open.stream_id;
    assert!(id >= STREAM_ACCEL_BASE, "accel ids sit above proxy ids: {id:#x}");
    host.send(id, Message::AccelEvent(AccelEventKind::Stdout(b"src/main.rs:1:fn main\n".to_vec())));
    assert_eq!(shim_next(&mut shim, &mut decoder), Some(Message::AccelEvent(AccelEventKind::Stdout(b"src/main.rs:1:fn main\n".to_vec()))));
    write_frame(&mut shim, 0, &Message::AccelCredit { bytes: 22 }).unwrap();
    let credit = host.next();
    assert_eq!((credit.stream_id, credit.message), (id, Message::AccelCredit { bytes: 22 }));
    host.send(id, Message::AccelEvent(AccelEventKind::Done(0)));
    assert_eq!(shim_next(&mut shim, &mut decoder), Some(Message::AccelEvent(AccelEventKind::Done(0))));
    assert_eq!(shim_next(&mut shim, &mut decoder), None, "the broker hangs up after the run");
    drop(shim);
    assert_quiet(&mut host, 10);
    // Events for a finished run go nowhere.
    host.send(id, Message::AccelEvent(AccelEventKind::Stdout(b"late".to_vec())));
    assert_quiet(&mut host, 11);

    // A shim that goes away mid-run (`rg foo | head`) cancels the host's run.
    let mut shim = connect();
    let mut decoder = FrameDecoder::new();
    write_frame(&mut shim, 0, &accel_open(&["foo"])).unwrap();
    let second = host.next().stream_id;
    assert!(second >= STREAM_ACCEL_BASE && second != id);
    host.send(second, Message::AccelEvent(AccelEventKind::Stdout(b"x\n".to_vec())));
    assert!(shim_next(&mut shim, &mut decoder).is_some());
    drop(shim);
    let cancel = host.next();
    assert_eq!((cancel.stream_id, cancel.message), (second, Message::AccelCancel));
    assert_quiet(&mut host, 12);

    // The shim's own cancel is forwarded once.
    let mut shim = connect();
    write_frame(&mut shim, 0, &accel_open(&["bar"])).unwrap();
    let third = host.next().stream_id;
    write_frame(&mut shim, 0, &Message::AccelCancel).unwrap();
    let cancel = host.next();
    assert_eq!((cancel.stream_id, cancel.message), (third, Message::AccelCancel));
    drop(shim);
    assert_quiet(&mut host, 13);

    // The real shim session over the broker: a fallback before any output.
    let session = std::thread::spawn({
        let socket = socket.clone();
        move || {
            let mut stream = UnixStream::connect(&socket).unwrap();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            (run_session(&mut stream, &accel_open(&["-P", "x"]), &mut out, &mut err), out)
        }
    });
    let fourth = host.next().stream_id;
    host.send(fourth, Message::AccelEvent(AccelEventKind::Fallback));
    assert_eq!(session.join().unwrap(), (Outcome::Fallback, Vec::new()));
    assert_quiet(&mut host, 14);

    // A shim that stops reading never stalls the transport: its events
    // queue, and past ACCEL_QUEUE_BYTES the run is cut off and cancelled,
    // once, while the guest still answers pings.
    let mut stalled = connect();
    write_frame(&mut stalled, 0, &accel_open(&["flood"])).unwrap();
    let flood = host.next().stream_id;
    let chunk = vec![b'x'; 64 * 1024];
    for _ in 0..=crate::mux::ACCEL_QUEUE_BYTES / chunk.len() + 8 {
        host.send(flood, Message::AccelEvent(AccelEventKind::Stdout(chunk.clone())));
    }
    let cancel = host.next();
    assert_eq!((cancel.stream_id, cancel.message), (flood, Message::AccelCancel));
    assert_quiet(&mut host, 15);
    drop(stalled);
    assert_quiet(&mut host, 16);

    // And a run whose stdout reader is gone: the shim reports the broken
    // pipe and its disconnect becomes the host's cancel.
    let session = std::thread::spawn({
        let socket = socket.clone();
        move || {
            let mut stream = UnixStream::connect(&socket).unwrap();
            run_session(&mut stream, &accel_open(&["y"]), &mut ClosedPipe, &mut Vec::new())
        }
    });
    let fifth = host.next().stream_id;
    host.send(fifth, Message::AccelEvent(AccelEventKind::Stdout(b"y\n".to_vec())));
    assert_eq!(session.join().unwrap(), Outcome::BrokenPipe);
    let cancel = host.next();
    assert_eq!((cancel.stream_id, cancel.message), (fifth, Message::AccelCancel));

    host.finish();
    assert!(!socket.exists(), "the socket is removed when the guest loop ends");
}

/// Stdout whose reader went away.
struct ClosedPipe;

impl Write for ClosedPipe {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |name| map.get(name).cloned()
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

#[test]
fn accel_shim_locale_operands_and_stat_vs_lstat() {
    assert_eq!(ShimTool::from_argv0("/usr/local/bin/rg"), Some(ShimTool::Rg));
    assert_eq!(ShimTool::from_argv0("grep"), Some(ShimTool::Grep));
    assert_eq!(ShimTool::from_argv0("find"), Some(ShimTool::Find));
    assert_eq!(ShimTool::from_argv0("softvm-accel-shim"), None);
    assert_eq!(ShimTool::Find.real_path(), std::path::Path::new("/usr/bin/find"));

    // LC_ALL, then LC_CTYPE, then LANG; empty counts as unset.
    let all = [("LC_ALL", "C"), ("LC_CTYPE", "en_US.UTF-8"), ("LANG", "de_DE.UTF-8")];
    assert_eq!(resolve_locale(&vars(&all)), "C");
    assert_eq!(resolve_locale(&vars(&[("LC_ALL", ""), ("LC_CTYPE", "en_US.UTF-8"), ("LANG", "x")])), "en_US.UTF-8");
    assert_eq!(resolve_locale(&vars(&[("LANG", "de_DE.UTF-8")])), "de_DE.UTF-8");
    assert_eq!(resolve_locale(&vars(&[])), "");

    let ops = |tool, args: &[&str]| path_operands(tool, &strings(args));
    let some = |paths: &[&str]| Ok(strings(paths));
    // rg: the first positional is the pattern unless -e or --files gave one.
    assert_eq!(ops(ShimTool::Rg, &["-n", "foo", "src", "docs"]), some(&["src", "docs"]));
    assert_eq!(ops(ShimTool::Rg, &["-e", "pat", "a", "b"]), some(&["a", "b"]));
    assert_eq!(ops(ShimTool::Rg, &["-epat", "a"]), some(&["a"]));
    assert_eq!(ops(ShimTool::Rg, &["--regexp=pat", "a"]), some(&["a"]));
    assert_eq!(ops(ShimTool::Rg, &["--regexp", "pat", "a"]), some(&["a"]));
    assert_eq!(ops(ShimTool::Rg, &["-m", "5", "foo", "a"]), some(&["a"]));
    assert_eq!(ops(ShimTool::Rg, &["-m5", "-g", "*.rs", "foo"]), some(&[]));
    assert_eq!(ops(ShimTool::Rg, &["--files", "src"]), some(&["src"]));
    assert_eq!(ops(ShimTool::Rg, &["--", "-foo", "a"]), some(&["a"]));
    // rg -I is --no-filename: it takes no value and needs no fallback.
    assert_eq!(ops(ShimTool::Rg, &["-I", "foo", "src"]), some(&["src"]));
    assert_eq!(ops(ShimTool::Rg, &["-nI", "foo", "src", "lib"]), some(&["src", "lib"]));
    assert_eq!(ops(ShimTool::Rg, &["--no-filename", "foo", "a"]), some(&["a"]));
    // rg -h is short help: the real rg prints it.
    assert_eq!(ops(ShimTool::Rg, &["-h"]), Err("rg -h prints help"));
    assert_eq!(ops(ShimTool::Rg, &["-nh", "foo"]), Err("rg -h prints help"));
    assert_eq!(ops(ShimTool::Rg, &["--help"]), Err("--help"));
    assert_eq!(ops(ShimTool::Rg, &["--version"]), Err("--version"));
    assert_eq!(ops(ShimTool::Rg, &["-V"]), Err("--version"));
    assert_eq!(ops(ShimTool::Rg, &["foo", "-"]), Err("stdin operand"));
    assert_eq!(ops(ShimTool::Rg, &["foo", "-A"]), Err("flag missing its value"));
    // grep: -h is --no-filename, -I skips binaries; neither takes a value.
    assert_eq!(ops(ShimTool::Grep, &["-rh", "foo", "dir"]), some(&["dir"]));
    assert_eq!(ops(ShimTool::Grep, &["-rI", "--include", "*.rs", "foo", "d1", "d2"]), some(&["d1", "d2"]));
    assert_eq!(ops(ShimTool::Grep, &["-r", "--exclude-dir=target", "-e", "x"]), some(&[]));
    // find: leading options, then the starting points.
    assert_eq!(ops(ShimTool::Find, &["-P", ".", "-name", "x"]), some(&["."]));
    assert_eq!(ops(ShimTool::Find, &[".", "src", "(", "-name", "x", ")"]), some(&[".", "src"]));
    assert_eq!(ops(ShimTool::Find, &["-name", "x"]), some(&[]));
    assert_eq!(ops(ShimTool::Find, &["--", "a", "!", "-type", "d"]), some(&["a"]));
    assert_eq!(ops(ShimTool::Find, &["-L", "."]), Err("find -L"));
    assert_eq!(ops(ShimTool::Find, &["-H", "."]), Err("find -H"));
    assert_eq!(ops(ShimTool::Find, &["-O3", "."]), Err("find debug/optimisation options"));

    // stat for rg and grep, lstat for find.
    let dir = std::env::temp_dir().join(format!("agent-vm-shim-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("real")).unwrap();
    std::fs::write(dir.join("real/f.txt"), b"x").unwrap();
    std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
    let ws = Workspace { root: dir.clone(), dev: std::fs::metadata(&dir).unwrap().dev() };
    let link = dir.join("link").display().to_string();
    let link_ino = std::fs::symlink_metadata(&link).unwrap().ino();
    let real_ino = std::fs::metadata(dir.join("real")).unwrap().ino();
    assert_ne!(link_ino, real_ino);
    let target = |ino| Ok(vec![AccelTarget { ino, display: link.clone() }]);
    assert_eq!(operand_targets(ShimTool::Find, &[link.clone()], &ws), target(link_ino), "find lstats");
    assert_eq!(operand_targets(ShimTool::Rg, &[link.clone()], &ws), target(real_ino), "rg stats");
    assert_eq!(operand_targets(ShimTool::Grep, &[link.clone()], &ws), target(real_ino), "grep -r stats");
    let missing = dir.join("missing").display().to_string();
    assert_eq!(operand_targets(ShimTool::Rg, &[missing], &ws), Err("operand cannot be statted"));
    let elsewhere = Workspace { root: dir.clone(), dev: ws.dev.wrapping_add(1) };
    assert_eq!(operand_targets(ShimTool::Find, &[link.clone()], &elsewhere), Err("operand outside the workspace"));
    assert_eq!(Workspace::mounted(&dir, false), None, "a plain directory is no workspace mount");
    assert_eq!(Workspace::mounted(&dir, true), None);

    // The whole AccelOpen: operands, locale, stdio and ignore config.
    let env = vars(&[("LANG", "C.UTF-8"), ("HOME", dir.to_str().unwrap()), ("RIPGREP_CONFIG_PATH", "")]);
    let stdio = StdioKind { stdin_is_tty: true, stdout_is_tty: false, stdin_is_pipe_or_file: false };
    let args = strings(&["-n", "fn", &link]);
    let open = build_open(ShimTool::Rg, &args, &ws, &env, stdio).unwrap();
    let cwd = std::fs::metadata(".").unwrap();
    let cwd_ino = if cwd.dev() == ws.dev { cwd.ino() } else { 0 };
    assert_eq!(
        open,
        Message::AccelOpen(AccelOpen {
            tool: 1,
            cwd_ino,
            args: args.clone(),
            targets: vec![AccelTarget { ino: real_ino, display: link.clone() }],
            stdin_is_tty: true,
            stdout_is_tty: false,
            stdin_is_pipe_or_file: false,
            locale: "C.UTF-8".to_string(),
            has_external_ignore_cfg: false,
            initial_credit: crate::accel_shim::INITIAL_CREDIT,
        })
    );
    // No operand and a working directory off the workspace: the real tool.
    assert_eq!(build_open(ShimTool::Rg, &strings(&["fn"]), &elsewhere, &env, stdio), Err("working directory outside the workspace"));
    // Ignore rules from outside the workspace's own files.
    assert!(!external_ignore_cfg(&env, &dir));
    assert!(external_ignore_cfg(&vars(&[("RIPGREP_CONFIG_PATH", "/etc/rg")]), &dir));
    std::fs::write(dir.join(".gitconfig"), b"[core]\n\texcludesFile = ~/.ignore\n").unwrap();
    assert!(external_ignore_cfg(&env, &dir), "core.excludesFile in ~/.gitconfig");
    // Only rg reads ignore rules, so only rg's open says so (each with the
    // link as a path operand, so the working directory may lie anywhere).
    let has_cfg = |tool, args: &[&str]| match build_open(tool, &strings(args), &ws, &env, stdio) {
        Ok(Message::AccelOpen(AccelOpen { has_external_ignore_cfg, .. })) => has_external_ignore_cfg,
        other => panic!("{other:?}"),
    };
    assert!(has_cfg(ShimTool::Rg, &["fn", &link]) && !has_cfg(ShimTool::Find, &[&link]) && !has_cfg(ShimTool::Grep, &["-r", "fn", &link]));
    // A command line above the protocol's limits runs the real tool.
    let many = vec!["-n".to_string(); makepad_agent_vm_proto::MAX_ACCEL_ARGS + 1];
    assert_eq!(build_open(ShimTool::Rg, &many, &ws, &env, stdio), Err("command line above the accel limits"));
    std::fs::write(dir.join(".gitconfig"), vec![b'#'; 256 * 1024 + 1]).unwrap();
    assert!(external_ignore_cfg(&env, &dir), "a config longer than what is read may set one past it");
    std::fs::remove_file(dir.join(".gitconfig")).unwrap();
    std::fs::create_dir_all(dir.join(".config/git")).unwrap();
    std::fs::write(dir.join(".config/git/ignore"), b"*.log\n").unwrap();
    assert!(external_ignore_cfg(&env, &dir), "the XDG global ignore");
    std::fs::remove_file(dir.join(".config/git/ignore")).unwrap();
    std::fs::create_dir_all(dir.join(".git/info")).unwrap();
    std::fs::write(dir.join(".git/config"), [b"[core]\n\texcludesFile = /x\n#".to_vec(), vec![b'#'; 256 * 1024]].concat()).unwrap();
    assert!(external_ignore_cfg(&vars(&[]), &dir), "the workspace's .git/config, read only up to its bound");
    std::fs::remove_file(dir.join(".git/config")).unwrap();
    std::fs::write(dir.join(".git/info/exclude"), b"secret\n").unwrap();
    assert!(external_ignore_cfg(&vars(&[]), &dir), ".git/info/exclude");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Plays the broker's side of one session on `peer`.
fn fake_broker(peer: UnixStream, script: Vec<Option<AccelEventKind>>) -> std::thread::JoinHandle<Vec<Message>> {
    std::thread::spawn(move || {
        let mut peer = peer;
        peer.set_read_timeout(Some(STEP)).unwrap();
        let mut decoder = FrameDecoder::new();
        let mut seen = vec![read_frame(&mut peer, &mut decoder).unwrap().unwrap().message];
        for step in script {
            match step {
                Some(kind) => {
                    let credit_due = matches!(&kind, AccelEventKind::Stdout(d) if !d.is_empty());
                    write_frame(&mut peer, 0, &Message::AccelEvent(kind)).unwrap();
                    if credit_due {
                        match read_frame(&mut peer, &mut decoder) {
                            Ok(Some(frame)) => seen.push(frame.message),
                            _ => break,
                        }
                    }
                }
                // Hang up.
                None => break,
            }
        }
        seen
    })
}

#[test]
fn accel_shim_session_relays_output_credit_and_fallback() {
    let run = |script: Vec<Option<AccelEventKind>>| {
        let (mut shim, peer) = UnixStream::pair().unwrap();
        let broker = fake_broker(peer, script);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let outcome = run_session(&mut shim, &accel_open(&["foo"]), &mut out, &mut err);
        drop(shim);
        (outcome, out, err, broker.join().unwrap())
    };
    use AccelEventKind::*;
    // Output, a credit per stdout chunk, stderr, and the exit code.
    let (outcome, out, err, seen) =
        run(vec![Some(Stdout(b"ab".to_vec())), Some(Stdout(Vec::new())), Some(Stderr(b"warn\n".to_vec())), Some(Stdout(b"c".to_vec())), Some(Done(1))]);
    assert_eq!((outcome, out, err), (Outcome::Exit(1), b"abc".to_vec(), b"warn\n".to_vec()));
    assert_eq!(seen, [accel_open(&["foo"]), Message::AccelCredit { bytes: 2 }, Message::AccelCredit { bytes: 1 }]);
    // The host's fallback before any output: run the real tool.
    assert_eq!(run(vec![Some(Fallback)]).0, Outcome::Fallback);
    // A broker that hangs up before any output: the real tool as well.
    assert_eq!(run(vec![None]).0, Outcome::Fallback);
    // After output began, neither may fall back: exit 2 with a message.
    let (outcome, out, err, _) = run(vec![Some(Stdout(b"x".to_vec())), Some(Fallback)]);
    assert_eq!((outcome, out), (Outcome::Exit(2), b"x".to_vec()));
    assert!(String::from_utf8_lossy(&err).contains("softvm-accel-shim"));
    assert_eq!(run(vec![Some(Stderr(b"e".to_vec())), None]).0, Outcome::Exit(2));
    // A closed stdout: the broken pipe is reported and no credit is sent.
    let (mut shim, peer) = UnixStream::pair().unwrap();
    let broker = fake_broker(peer, vec![Some(Stdout(b"y".to_vec()))]);
    assert_eq!(run_session(&mut shim, &accel_open(&["y"]), &mut ClosedPipe, &mut Vec::new()), Outcome::BrokenPipe);
    drop(shim);
    assert_eq!(broker.join().unwrap(), [accel_open(&["y"])]);
    // The broker sent the last stdout and Done back to back and shut its
    // side before the shim's credit: the credit fails, the run still ends
    // with Done(0) and the output whole.
    let mut events = Vec::new();
    for kind in [Stdout(b"last line\n".to_vec()), Done(0)] {
        events.extend(makepad_agent_vm_proto::encode_frame(0, &Message::AccelEvent(kind)).unwrap());
    }
    let mut stream = BrokerGone { events: std::io::Cursor::new(events), writes: 0 };
    let mut out = Vec::new();
    assert_eq!(run_session(&mut stream, &accel_open(&["z"]), &mut out, &mut Vec::new()), Outcome::Exit(0));
    assert_eq!((out, stream.writes), (b"last line\n".to_vec(), 2), "the open went out; the one credit failed");
}

/// A broker that took the open, queued its last events and shut its side:
/// every write after the first fails.
struct BrokerGone {
    events: std::io::Cursor<Vec<u8>>,
    writes: usize,
}

impl std::io::Read for BrokerGone {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.events.read(buf)
    }
}

impl Write for BrokerGone {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.writes += 1;
        if self.writes == 1 {
            Ok(buf.len())
        } else {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[test]
fn accel_broker_caps_sessions_and_stop_closes_idle_shims() {
    use crate::accel_broker::{AccelBroker, MAX_ACCEL_SESSIONS};
    use crate::mux::{FrameSink, StreamTable, SINK_MAX_FRAMES};
    let socket = std::env::temp_dir().join(format!("agent-vm-accel-cap-{}.sock", std::process::id()));
    let broker = AccelBroker::start(&socket, FrameSink::new(Box::new(std::io::sink()), Arc::new(|| {})), StreamTable::default()).unwrap();
    // Shims that connect and never send their open each hold a session.
    let idle: Vec<UnixStream> = (0..MAX_ACCEL_SESSIONS)
        .map(|_| {
            let shim = UnixStream::connect(&socket).unwrap();
            shim.set_read_timeout(Some(STEP)).unwrap();
            shim
        })
        .collect();
    // One more is told to run the real tool and hung up on, at once.
    let mut extra = UnixStream::connect(&socket).unwrap();
    extra.set_read_timeout(Some(STEP)).unwrap();
    let mut decoder = FrameDecoder::new();
    assert_eq!(shim_next(&mut extra, &mut decoder), Some(Message::AccelEvent(AccelEventKind::Fallback)));
    assert_eq!(shim_next(&mut extra, &mut decoder), None);
    assert_eq!(broker.sessions(), MAX_ACCEL_SESSIONS);
    // Stopping shuts every accepted socket, those idle ones included, and
    // returns once the accept loop has ended.
    broker.stop();
    assert_eq!(broker.sessions(), 0);
    for mut shim in idle {
        assert_eq!(std::io::Read::read(&mut shim, &mut [0u8; 8]).unwrap(), 0, "the broker hung up");
    }
    assert!(!socket.exists());

    // The stream table's side: a cut-off run ends its events and owes the
    // host one cancel, which the first `cut_off` (or the overflow) claims.
    let table = StreamTable::default();
    let (id, mut events) = table.open_accel().unwrap();
    assert!(table.deliver_accel(id, AccelEventKind::Stdout(b"a".to_vec())));
    assert!(table.cut_off(id), "the first cut-off owns the cancel");
    assert!(!table.cut_off(id));
    assert!(table.deliver_accel(id, AccelEventKind::Done(0)), "events after the cut-off are dropped");
    assert_eq!(events.next(), Some(AccelEventKind::Stdout(b"a".to_vec())));
    assert_eq!(events.next(), None);
    let (other, other_events) = table.open_accel().unwrap();
    assert_ne!(other, id, "a cut-off id stays taken until it is removed");
    table.remove(id);
    assert_eq!(table.len(), 1);
    // A shim side that already ended (its events dropped) does not spend
    // the run's cancel: its owner still claims it.
    drop(other_events);
    assert!(table.deliver_accel(other, AccelEventKind::Stdout(b"b".to_vec())));
    assert!(table.cut_off(other), "the owner still owes the host its cancel");

    // The sink's urgent lane never waits on a stuck writer; past
    // SINK_MAX_FRAMES it and its transport shut down and a bulk sender is
    // told, not parked.
    let (_unstick, stuck) = channel::<()>();
    let (shut, shut_seen) = channel::<()>();
    let sink = FrameSink::new(Box::new(Stuck(stuck)), Arc::new(move || shut.send(()).unwrap_or_default()));
    let sent = (0..2 * SINK_MAX_FRAMES).take_while(|_| sink.send_urgent(STREAM_CONTROL, &Message::TemplateReady).is_ok()).count();
    assert!((SINK_MAX_FRAMES..2 * SINK_MAX_FRAMES).contains(&sent), "{sent} frames went in");
    assert!(sink.send(STREAM_PTY, &Message::TemplateReady).is_err());
    assert!(shut_seen.try_recv().is_ok(), "the overflow shuts the transport down");
    // The closer ends a read or a write that waits: a socket's, and a
    // character device's (pipes here), which no shutdown reaches.
    let ((_peer, unix), (pipe, _writer), (_reader, full)) = (UnixStream::pair().unwrap(), std::io::pipe().unwrap(), std::io::pipe().unwrap());
    let fd = |end: std::os::fd::OwnedFd| GuestTransport::Fd(end.into());
    for (transport, write) in [(GuestTransport::Unix(unix), false), (fd(pipe.into()), false), (fd(full.into()), true)] {
        let (mut reader, mut writer, closer) = transport.split().unwrap();
        let waiting = std::thread::spawn(move || if write { writer.write_all(&vec![0; 1 << 20]) } else { reader.read(&mut [0; 8]).map(drop) });
        std::thread::sleep(Duration::from_millis(20));
        closer();
        assert_eq!(waiting.join().unwrap().map_err(|err| err.kind()), Err(std::io::ErrorKind::ConnectionAborted), "write {write}");
    }
}

/// A transport writer that never gets its first frame out.
struct Stuck(Receiver<()>);

impl Write for Stuck {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.recv();
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[test]
fn assigned_gpu_requires_its_own_display_function_and_render_node() {
    use crate::boot_probe::{pci_render_node, virtio_render_node};
    use std::fs;
    let root = std::env::temp_dir().join(format!("agent-vm-pci-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let devices = root.join("sys/bus/pci/devices");
    let pci = devices.join("0000:00:01.0");
    let node = root.join("dev/dri/renderD129");
    fs::create_dir_all(node.parent().unwrap()).unwrap();
    fs::write(&node, "").unwrap();
    fs::create_dir_all(pci.join("drm/card0")).unwrap();
    fs::write(pci.join("vendor"), "0x1234\n").unwrap();
    fs::write(pci.join("device"), "0xabcd\n").unwrap();
    fs::write(pci.join("class"), "0x030200\n").unwrap();
    let find = || pci_render_node(&root, 0x1234, 0xabcd);
    assert_eq!(find(), None, "a card and an unrelated render node");
    fs::rename(pci.join("drm/card0"), pci.join("drm/renderD129")).unwrap();
    assert_eq!(find(), Some(node.clone()));
    assert_eq!(virtio_render_node(&root), None);
    assert_eq!(pci_render_node(&root, 0x1235, 0xabcd), None);
    assert_eq!(pci_render_node(&root, 0x1234, 0xabce), None);
    for class in ["0x040300", "malformed"] {
        fs::write(pci.join("class"), class).unwrap();
        assert_eq!(find(), None);
    }
    fs::write(pci.join("class"), "0x030000").unwrap();
    assert_eq!(find(), Some(node));
    fs::rename(&pci, devices.join("0000:00:02.0")).unwrap();
    assert_eq!(find(), None, "matching GPU at the wrong guest address");
    fs::rename(devices.join("0000:00:02.0"), &pci).unwrap();
    fs::write(pci.join("vendor"), "0x1af4").unwrap();
    fs::write(pci.join("device"), "0x1050").unwrap();
    assert_eq!(pci_render_node(&root, 0x1af4, 0x1050), None, "virtio is not a physical GPU");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn guest_boot_picks_its_link_checks_busy_mounts_and_never_steps_the_clock_back() {
    use crate::boot_probe::{await_host_link, host_link, shows_workspace_mount, virtio_render_node, HostLink, AGENT_PORT_NAME, PORT_DEVICE, PORT_SYSFS};
    let root = std::env::temp_dir().join(format!("agent-vm-boot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let device = |name: &str, id: &str| {
        let dir = root.join("sys/bus/virtio/devices").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("device"), id).unwrap();
    };
    std::fs::create_dir_all(root.join("proc")).unwrap();
    std::fs::write(root.join("proc/cmdline"), "console=ttyAMA0 quiet\n").unwrap();
    assert_eq!(host_link(&root, false), None, "nothing at all is no answer");
    assert_eq!(host_link(&root, true), Some(HostLink::Vsock), "a guest-to-host vsock transport");
    // The soft VM's console is there before its agent port appears, but a
    // console alone is no sure sign until the window has passed.
    device("virtio0", "0x0003\n");
    device("virtio1", "0x001a\n");
    let drm = root.join("sys/bus/virtio/devices/virtio1/drm");
    let node = root.join("dev/dri/renderD129");
    std::fs::create_dir_all(node.parent().unwrap()).unwrap();
    std::fs::write(&node, "").unwrap();
    std::fs::create_dir_all(drm.join("renderD129")).unwrap();
    assert!(virtio_render_node(&root).is_none());
    device("virtio1", "0x0010\n");
    assert_eq!(virtio_render_node(&root), Some(node.clone()));
    std::fs::rename(drm.join("renderD129"), drm.join("card0")).unwrap();
    assert!(virtio_render_node(&root).is_none());
    std::fs::rename(drm.join("card0"), drm.join("renderD129")).unwrap();
    std::fs::remove_file(node).unwrap();
    assert!(virtio_render_node(&root).is_none());
    device("virtio1", "0x001a\n");
    assert_eq!(host_link(&root, false), None, "a generic console is inconclusive");
    let asked = std::cell::Cell::new(0);
    let late_vsock = || { asked.set(asked.get() + 1); asked.get() > 2 };
    assert_eq!(await_host_link(&root, late_vsock, Duration::from_secs(5)), HostLink::Vsock, "vsock that comes up in the window");
    assert_eq!(await_host_link(&root, || false, Duration::ZERO), HostLink::SoftVm, "after it, a console without vsock");
    device("virtio2", "0x0013\n");
    std::fs::create_dir_all(root.join(PORT_SYSFS)).unwrap();
    std::fs::write(root.join(PORT_SYSFS).join("name"), "org.other.port\n").unwrap();
    std::fs::create_dir_all(root.join("dev")).unwrap();
    std::fs::write(root.join(PORT_DEVICE), "").unwrap();
    assert_eq!(host_link(&root, false), Some(HostLink::Vsock), "a vsock device; a port of another name is not the agent's");
    std::fs::write(root.join(PORT_SYSFS).join("name"), format!("{AGENT_PORT_NAME}\n")).unwrap();
    assert_eq!(host_link(&root, true), Some(HostLink::SoftVm), "the agent port, by its name");
    std::fs::remove_file(root.join(PORT_SYSFS).join("name")).unwrap();
    assert_eq!(host_link(&root, true), Some(HostLink::SoftVm), "its device, with no name to read");
    std::fs::remove_file(root.join(PORT_DEVICE)).unwrap();
    std::fs::write(root.join("proc/cmdline"), "console=ttyAMA0 makepad.softvm=1\n").unwrap();
    assert_eq!(host_link(&root, true), Some(HostLink::SoftVm), "the command line says so outright");
    std::fs::write(root.join("proc/cmdline"), "makepad.devhub=10 prefix.makepad.devhub=1").unwrap();
    assert_eq!(host_link(&root, true), Some(HostLink::Vsock));
    std::fs::write(root.join("proc/cmdline"), "init=/init makepad.devhub=1\n").unwrap();
    assert_eq!(host_link(&root, false), Some(HostLink::DevHub));
    let attempts = std::cell::Cell::new(0);
    let vsock = || { attempts.set(attempts.get() + 1); attempts.get() == 2 };
    assert_eq!(await_host_link(&root, vsock, Duration::ZERO), HostLink::DevHub);
    assert_eq!(attempts.get(), 2, "a build guest waits for vsock even with a console");
    assert!(crate::boot_probe::devtmpfs_mounted("devtmpfs /dev devtmpfs rw 0 0"));
    assert!(!crate::boot_probe::devtmpfs_mounted("devtmpfs /dev devtmpfs rw 0 0\ntmpfs /dev tmpfs rw 0 0"));
    assert!(crate::boot_probe::target_mounted("/dev/vdb /target ext4 rw,relatime 0 0").unwrap());
    assert!(crate::boot_probe::target_mounted("/dev/vdb /target ext2 rw 0 0\ntmpfs /target tmpfs rw 0 0").is_err());
    let _ = std::fs::remove_dir_all(&root);

    // A busy mount counts only as this very mount.
    let mounts = "proc /proc proc rw,nosuid 0 0\nworkspace /workspace virtiofs ro,relatime 0 0\n";
    assert!(shows_workspace_mount(mounts, "workspace", "/workspace", true));
    assert!(!shows_workspace_mount(mounts, "workspace", "/workspace", false), "read-only was not asked");
    assert!(!shows_workspace_mount(mounts, "other", "/workspace", true), "another tag");
    assert!(!shows_workspace_mount(mounts, "workspace", "/elsewhere", true), "another target");
    let covered = format!("{mounts}tmpfs /workspace tmpfs rw 0 0\n");
    assert!(!shows_workspace_mount(&covered, "workspace", "/workspace", true), "covered by a later mount");
    let spaced = "my\\040tag /my\\040work virtiofs rw 0 0\n";
    assert!(shows_workspace_mount(spaced, "my tag", "/my work", false), "octal-escaped tags and targets");

    // ClockSync moves the clock forward only, by more than the margin.
    use crate::sys::{clock_moves_forward, CLOCK_FORWARD_MARGIN_NS};
    let now = 1_765_000_000_000_000_000;
    assert!(!clock_moves_forward(now, now - 1));
    assert!(!clock_moves_forward(now, now + CLOCK_FORWARD_MARGIN_NS), "too close to race backward");
    assert!(clock_moves_forward(now, now + CLOCK_FORWARD_MARGIN_NS + 1));
    assert!(!clock_moves_forward(u64::MAX - 5, u64::MAX));
}

fn exec_open(script: &str, stdin_open: bool) -> Message {
    Message::ExecOpen {
        argv: ["/bin/sh", "-c", script].map(String::from).to_vec(),
        cwd: String::new(),
        env: vec![("EXEC_TEST_VAR".to_string(), "from-host".to_string())],
        stdin_open,
        stdout_credit: 4096,
        stderr_credit: 4096,
    }
}

#[test]
fn exec_frames_are_ordered_gated_and_held_to_their_window() {
    let mut host = ScriptedHost::start(GuestConfig::local());
    let id = STREAM_EXEC_BASE;

    // Ack first, exit last; the environment is the configured one plus the
    // host's, never this process's.
    std::env::set_var("EXEC_TEST_LEAK", "host-secret");
    host.send(id, exec_open("printf '%s[%s]' \"$EXEC_TEST_VAR\" \"$EXEC_TEST_LEAK\"; exit 4", false));
    assert_eq!(host.next().message, Message::ExecAck { ok: true, reason: String::new() });
    let (mut out, mut eofs) = (Vec::new(), 0);
    loop {
        let frame = host.next();
        assert_eq!(frame.stream_id, id);
        match frame.message {
            Message::ExecOut { port: 1, data } => out.extend(data),
            Message::ExecEof { .. } => eofs += 1,
            Message::ExecExit { code, signal } => {
                assert_eq!((code, signal, eofs), (4, 0, 2));
                break;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(out, b"from-host[]");

    // Outside the exec range nothing starts.
    host.send(STREAM_PTY, exec_open("true", false));
    assert!(matches!(host.next().message, Message::ExecAck { ok: false, .. }));

    // A host that sends past the stdin window loses that exec.
    host.send(id + 1, exec_open("exec sleep 30", true));
    assert_eq!(host.next().message, Message::ExecAck { ok: true, reason: String::new() });
    // Far past the window and whatever the program's pipe takes in.
    for _ in 0..4 * EXEC_STDIN_WINDOW as usize / MAX_DATA_CHUNK {
        host.send(id + 1, Message::ExecStdin { data: vec![0; MAX_DATA_CHUNK] });
    }
    loop {
        match host.next().message {
            Message::ExecExit { signal, .. } => {
                assert_eq!(signal, SIGKILL);
                break;
            }
            Message::ExecEof { .. } | Message::ExecCredit { port: 0, .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    host.finish();

    // Behind the resume gate nothing starts either.
    let mut host = ScriptedHost::start(GuestConfig { resume_gate: true, ..GuestConfig::local() });
    assert_eq!(host.next().message, Message::TemplateReady);
    host.send(id, exec_open("true", false));
    assert_eq!(host.next().message, Message::ExecAck { ok: false, reason: NOT_RESUMED.to_string() });
    host.finish();
}

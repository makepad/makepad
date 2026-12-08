//! End to end: the real guest init and the real host supervisor, joined over
//! a loopback socket pair instead of virtio-vsock. An agent in a real PTY,
//! its terminal rendered by the VT100 screen, its network going through the
//! guest's proxy shim and the host's egress proxy, its file changes going
//! through the workspace gate. No kernel and no VM are involved.

use crate::backend::{Isolation, ProcessFallbackBackend, VmState};
use crate::cow_workspace::{DiffKind, Workspace, WorkspaceMode};
use crate::proxy::tests::TableResolver;
use crate::proxy::{Dialer, EgressProxy, InjectRule, InjectUpstream, ProxyPolicy, UpstreamConn};
use crate::supervisor::{HostEvent, HostSession, SpawnRequest};
use crate::terminal::Terminal;
use makepad_agent_vm_init::GuestConfig;
use makepad_agent_vm_proto::io::write_frame;
use makepad_agent_vm_proto::{Message, SIGTERM, STREAM_PTY, SURFACE_FORMAT_XRGB8888};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A failing test must end, not hang: the longest any step may take.
const STEP: Duration = Duration::from_secs(20);

const SECRET: &str = "sk-host-only-0123456789";

/// Sends each allow-listed test host to a local server standing in for it.
struct MapDialer {
    targets: HashMap<&'static str, SocketAddr>,
}

impl Dialer for MapDialer {
    fn dial(&self, host: &str, _addr: SocketAddr, _tls: bool) -> io::Result<UpstreamConn> {
        let target = self.targets.get(host).ok_or_else(|| io::Error::other("no such test upstream"))?;
        UpstreamConn::from_tcp(TcpStream::connect(target)?)
    }
}

/// An upstream that echoes every byte back.
fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 || stream.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    addr
}

/// An upstream HTTP API: it hands every request head it gets to the test and
/// answers 200.
fn api_server() -> (SocketAddr, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (heads, seen) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let heads: Sender<String> = heads.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let _ = heads.send(String::from_utf8_lossy(&head).into_owned());
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nkey taken");
            });
        }
    });
    (addr, seen)
}

/// The supervisor's side of the test: events fed into a terminal screen.
struct Host {
    session: HostSession,
    woken: Receiver<()>,
    screen: Terminal,
    raw: String,
    exit: Option<(i32, i32)>,
    pong: Option<u64>,
    closed: bool,
}

impl Host {
    /// Applies the events that are ready, then waits for the next wake-up.
    /// `until` is checked after every batch.
    fn pump_until(&mut self, what: &str, until: impl Fn(&Host) -> bool) {
        loop {
            while let Some(event) = self.session.try_event() {
                match event {
                    HostEvent::PtyOut { stream_id, data } => {
                        assert_eq!(stream_id, STREAM_PTY);
                        self.raw.push_str(&String::from_utf8_lossy(&data));
                        self.screen.feed(&data);
                        // Reports the program asked the terminal for.
                        let answers = self.screen.take_responses();
                        self.session.pty_input(STREAM_PTY, &answers).unwrap();
                    }
                    HostEvent::Exit { code, signal, .. } => self.exit = Some((code, signal)),
                    HostEvent::Pong { seq, .. } => self.pong = Some(seq),
                    HostEvent::Surface => {}
                    HostEvent::Closed { error } => {
                        assert_eq!(error, None, "a clean close");
                        self.closed = true;
                    }
                }
            }
            if until(self) {
                return;
            }
            self.woken.recv_timeout(STEP).unwrap_or_else(|_| {
                panic!("timed out waiting for {what}; screen:\n{}\nraw: {:?}", self.screen.text(), self.raw)
            });
        }
    }

    fn run(&mut self, script: &str) -> (i32, i32) {
        self.exit = None;
        self.raw.clear();
        self.session
            .spawn_agent(
                STREAM_PTY,
                &SpawnRequest {
                    bin: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: String::new(),
                    cols: 60,
                    rows: 12,
                },
            )
            .unwrap();
        self.pump_until("the agent to exit", |host| host.exit.is_some());
        self.exit.unwrap()
    }
}

fn read_response(stream: &mut TcpStream) -> String {
    stream.set_read_timeout(Some(STEP)).unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).expect("the response before the step limit");
    String::from_utf8_lossy(&out).into_owned()
}

fn read_until(stream: &mut TcpStream, needle: &str) -> String {
    stream.set_read_timeout(Some(STEP)).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    while !String::from_utf8_lossy(&out).contains(needle) {
        let n = stream.read(&mut buf).expect("bytes before the step limit");
        assert!(n > 0, "stream ended before {needle:?}: {:?}", String::from_utf8_lossy(&out));
        out.extend_from_slice(&buf[..n]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn guest_init_and_host_supervisor_end_to_end_over_loopback() {
    // A host workspace, and the copy-on-write sandbox the guest works in.
    let scratch = std::env::temp_dir().join(format!("agent-vm-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(scratch.join("project")).unwrap();
    std::fs::write(scratch.join("project/notes.txt"), "from the host\n").unwrap();
    let workspace =
        Workspace::prepare(&scratch.join("project"), &scratch.join("sandboxes"), WorkspaceMode::CopyOnWrite, &[]).unwrap();

    // The egress proxy: two allow-listed hosts with local stand-ins, one
    // with a host-side credential, and names that must be refused.
    let (api_addr, api_heads) = api_server();
    let dialer = MapDialer {
        targets: HashMap::from([("tunnel.example.com", echo_server()), ("keys.example.com", api_addr)]),
    };
    let resolver = TableResolver {
        table: HashMap::from([
            ("tunnel.example.com", vec!["93.184.215.14"]),
            ("keys.example.com", vec!["93.184.215.15"]),
            ("metadata.example.com", vec!["169.254.169.254"]),
            ("lan.example.com", vec!["192.168.77.5"]),
        ]),
        lookups: Arc::default(),
    };
    let mut policy = ProxyPolicy::deny_all();
    policy.set_allow_list(["tunnel.example.com", "metadata.example.com", "lan.example.com"]);
    policy.add_inject_rule(
        InjectRule::new(
            "keys.example.com",
            vec![("x-api-key".to_string(), SECRET.to_string())],
            InjectUpstream::PlainHttp,
        )
        .unwrap(),
    );
    let proxy = Arc::new(EgressProxy::with_parts(policy, Box::new(resolver), Box::new(dialer)));

    // The guest init, over the socket pair that stands in for vsock.
    let surface_socket = scratch.join("surface.sock");
    let mut config = GuestConfig::local();
    config.default_cwd = workspace.share_path();
    config.surface_socket = Some(surface_socket.clone());
    let (mut backend, transport) = ProcessFallbackBackend::start(config).unwrap();
    assert_eq!(backend.isolation(), Isolation::PreviewNoIsolation, "never labelled as a VM");
    assert_eq!(backend.state(), VmState::Running);

    let (wake_tx, woken) = channel();
    let wake_tx = Mutex::new(wake_tx);
    let wake = Arc::new(move || {
        let _ = wake_tx.lock().unwrap().send(());
    });
    let session = HostSession::start(transport, proxy.clone(), wake).unwrap();
    let mut host = Host { session, woken, screen: Terminal::new(60, 12), raw: String::new(), exit: None, pong: None, closed: false };

    // Control channel.
    host.session.ping(7).unwrap();
    host.pump_until("the pong", |host| host.pong == Some(7));

    // An agent in a PTY: coloured output lands on the screen as cells, the
    // working directory is the sandbox, the environment carries the proxy
    // and nothing of the host's.
    std::env::set_var("AGENT_VM_E2E_HOST_SECRET", SECRET);
    let (code, signal) = host.run(
        "printf '\\033[1;32mready\\033[0m in %s\\r\\n' \"$(basename \"$PWD\")\"; printf 'proxy=%s leak=[%s]' \"$HTTP_PROXY\" \"$AGENT_VM_E2E_HOST_SECRET\"; cat notes.txt >/dev/null && exit 5",
    );
    assert_eq!((code, signal), (5, 0), "the exit status crosses the protocol");
    assert_eq!(host.screen.row_text(0), "ready in workspace");
    let cell = host.screen.row(0)[0];
    assert_eq!((cell.ch, cell.fg), ('r', crate::terminal::Color::Indexed(2)), "SGR colour parsed");
    assert_ne!(cell.attrs & crate::terminal::attr::BOLD, 0);
    assert!(host.raw.contains("leak=[]"), "the host environment never reaches the agent: {:?}", host.raw);
    let shim = host.raw.split("proxy=http://").nth(1).and_then(|rest| rest.split(' ').next()).expect("the proxy url").to_string();

    // Typed input, a resize and a signal.
    host.exit = None;
    host.screen = Terminal::new(60, 12);
    host.session
        .spawn_agent(
            STREAM_PTY,
            &SpawnRequest {
                bin: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "stty -echo; printf 'name? '; read name; printf 'hi %s, ' \"$name\"; stty size; echo hello > made-by-agent.txt; echo edited >> notes.txt; printf 'files written'; exec sleep 600".to_string()],
                cols: 60,
                rows: 12,
                ..SpawnRequest::default()
            },
        )
        .unwrap();
    host.pump_until("the prompt", |host| host.screen.row_text(0).starts_with("name?"));
    host.session.resize(STREAM_PTY, 77, 21).unwrap();
    host.screen.resize(77, 21);
    host.session.pty_input(STREAM_PTY, b"makepad\n").unwrap();
    host.pump_until("the agent's files", |host| host.screen.row_text(1) == "files written");
    assert_eq!(host.screen.row_text(0), "name? hi makepad, 21 77");
    host.session.signal(STREAM_PTY, SIGTERM).unwrap();
    host.pump_until("the signalled exit", |host| host.exit.is_some());
    assert_eq!(host.exit, Some((128 + SIGTERM, SIGTERM)));

    // The workspace gate: the agent's changes are in the sandbox only.
    assert_eq!(std::fs::read_to_string(scratch.join("project/notes.txt")).unwrap(), "from the host\n");
    let diff = workspace.diff().unwrap();
    let listed: Vec<(String, DiffKind)> =
        diff.entries.iter().map(|e| (e.path.display().to_string(), e.kind)).collect();
    assert_eq!(
        listed,
        [("made-by-agent.txt".to_string(), DiffKind::Added), ("notes.txt".to_string(), DiffKind::Modified)]
    );
    let report = workspace.apply_approved_diff(&diff.entries[..1]).unwrap();
    assert_eq!(report.applied, [PathBuf::from("made-by-agent.txt")]);
    assert_eq!(std::fs::read_to_string(scratch.join("project/made-by-agent.txt")).unwrap(), "hello\n");
    assert_eq!(std::fs::read_to_string(scratch.join("project/notes.txt")).unwrap(), "from the host\n", "not approved, not applied");

    // Egress, as a program in the guest would do it: through the shim.
    // An allow-listed tunnel carries bytes both ways.
    let mut client = TcpStream::connect(&shim).unwrap();
    client.write_all(b"CONNECT tunnel.example.com:443 HTTP/1.1\r\n\r\n").unwrap();
    read_until(&mut client, "200 Connection Established\r\n\r\n");
    client.write_all(b"tls-bytes").unwrap();
    assert!(read_until(&mut client, "tls-bytes").ends_with("tls-bytes"));
    drop(client);

    // Refused: not on the list, a metadata address, a LAN address, an IP.
    for (target, why) in [
        ("unlisted.example.net:443", "not on the allow-list"),
        ("metadata.example.com:443", "metadata"),
        ("lan.example.com:443", "private LAN"),
        ("169.254.169.254:80", "IP address literals"),
        ("tunnel.example.com:22", "port 22"),
    ] {
        let mut client = TcpStream::connect(&shim).unwrap();
        client.write_all(format!("CONNECT {target} HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
        let response = read_response(&mut client);
        assert!(response.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{target}: {response:?}");
        assert!(response.contains(why), "{target}: {response:?}");
    }

    // A plain request to the API host: the key is added on the host; the
    // guest's own attempt at the header is dropped; the guest sees only the
    // response.
    let mut client = TcpStream::connect(&shim).unwrap();
    client
        .write_all(b"POST http://keys.example.com/v1/chat HTTP/1.1\r\nHost: keys.example.com\r\nX-Api-Key: guest-guess\r\nContent-Length: 0\r\n\r\n")
        .unwrap();
    let response = read_response(&mut client);
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n") && response.ends_with("key taken"), "{response:?}");
    assert!(!response.contains(SECRET));
    let head = api_heads.recv_timeout(STEP).expect("the API saw the request");
    assert!(head.starts_with("POST /v1/chat HTTP/1.1\r\n"), "{head:?}");
    assert!(head.contains(&format!("x-api-key: {SECRET}\r\n")), "{head:?}");
    assert!(!head.contains("guest-guess"), "{head:?}");

    // The firewall log has every decision; counts settle once streams end.
    host.pump_until("the streams to close", |host| host.session.proxy_stream_count() == 0);
    let log = proxy.audit_snapshot();
    let line = |host: &str| log.iter().find(|e| e.host == host).unwrap_or_else(|| panic!("no log line for {host}: {log:?}"));
    let tunnel = line("tunnel.example.com");
    assert!(tunnel.allowed && tunnel.bytes_tx == 9 && tunnel.bytes_rx == 9, "{tunnel:?}");
    let keys = line("keys.example.com");
    assert!(keys.allowed && keys.reason.contains("x-api-key") && !keys.reason.contains(SECRET), "{keys:?}");
    assert!(keys.bytes_rx > 0 && keys.bytes_tx > 0);
    assert_eq!(log.iter().filter(|e| !e.allowed).count(), 5);
    assert!(!line("metadata.example.com").allowed);
    assert!(!format!("{log:?}").contains(SECRET), "the key never reaches the log");

    // A guest surface reaches the host as pixels the widget can blit.
    let mut source = std::os::unix::net::UnixStream::connect(&surface_socket).unwrap();
    let frame = Message::SurfaceFrame {
        width: 2,
        height: 1,
        stride: 8,
        format: SURFACE_FORMAT_XRGB8888,
        pixels: vec![0, 0, 255, 0, 0, 255, 0, 0],
    };
    write_frame(&mut source, 0, &frame).unwrap();
    let mut surface = None;
    while surface.is_none() {
        host.woken.recv_timeout(STEP).expect("the surface");
        surface = host.session.take_surface();
    }
    let surface = surface.unwrap();
    assert_eq!((surface.width, surface.height), (2, 1));
    assert_eq!(surface.to_argb(), [0xffff_0000, 0xff00_ff00], "red, then green");

    // A hard stop: an agent that would run for ten minutes is gone at once.
    host.exit = None;
    host.session
        .spawn_agent(
            STREAM_PTY,
            &SpawnRequest {
                bin: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "echo $$ > agent.pid; printf 'pid written'; exec sleep 600".to_string()],
                cols: 60,
                rows: 12,
                ..SpawnRequest::default()
            },
        )
        .unwrap();
    let pid_file = workspace.share_path().join("agent.pid");
    host.pump_until("the long-running agent", |host| host.raw.contains("pid written"));
    let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
    let took = backend.stop_force();
    assert!(took < Duration::from_secs(5), "the stop took {took:?}");
    assert_eq!(backend.state(), VmState::Stopped);
    host.pump_until("the session to close", |host| host.closed);
    assert!(host.session.is_closed());
    assert_eq!(host.session.pty_input(STREAM_PTY, b"x"), Err(crate::supervisor::SendError::Closed));
    // The agent's process is gone (signal 0 only asks whether it exists).
    let mut gone = false;
    for _ in 0..200 {
        let alive = std::process::Command::new("/bin/kill").args(["-0", &pid]).stderr(std::process::Stdio::null()).status().unwrap().success();
        if !alive {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(gone, "the agent survived the stop");

    workspace.discard_sandbox().unwrap();
    std::fs::remove_dir_all(&scratch).unwrap();
}

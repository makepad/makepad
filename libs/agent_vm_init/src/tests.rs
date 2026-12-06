//! The guest loop against a scripted host over loopback TCP: no kernel, no
//! VM, the real PTY and the real proxy shim.

use crate::{run_guest, GuestConfig, GuestTransport};
use makepad_agent_vm_proto::io::{read_frame, write_frame};
use makepad_agent_vm_proto::{
    Frame, FrameDecoder, Message, SIGTERM, STREAM_CONTROL, STREAM_PTY, STREAM_SURFACE,
    SURFACE_FORMAT_RGBA8888,
};
use std::io::{Read, Write};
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

//! The real host session and the real guest init over loopback: pipes,
//! credit, signals and a dropped transport. No kernel, no VM.

use super::*;
use crate::proxy::{EgressProxy, ProxyPolicy};
use crate::supervisor::HostTransport;
use makepad_agent_vm_init::{run_guest, GuestConfig, GuestTransport};
use makepad_agent_vm_proto::SIGINT;
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A failing test must end, not hang.
const STEP: Duration = Duration::from_secs(20);

struct Rig {
    session: HostSession,
    woken: Receiver<()>,
    wire: TcpStream,
    guest: JoinHandle<io::Result<()>>,
}

/// What one exec reported up to its end.
#[derive(Default)]
struct Run {
    out: [Vec<u8>; 2],
    eof: [bool; 2],
    end: Option<ExecEvent>,
}

impl Rig {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let guest = std::thread::spawn(move || run_guest(GuestTransport::connect_tcp(addr)?, GuestConfig::local()));
        let (stream, _) = listener.accept().unwrap();
        let wire = stream.try_clone().unwrap();
        let (wake, woken) = channel();
        let proxy = Arc::new(EgressProxy::new(ProxyPolicy::deny_all()));
        let session = HostSession::start(
            HostTransport::from_tcp(stream).unwrap(),
            proxy,
            Arc::new(move || {
                let _ = wake.send(());
            }),
        )
        .unwrap();
        Self { session, woken, wire, guest }
    }

    fn event(&self) -> ExecEvent {
        loop {
            if let Some(event) = self.session.try_exec_event() {
                return event;
            }
            self.woken.recv_timeout(STEP).expect("an exec event");
        }
    }

    /// Collects `id` until its end or until `stop`, returning credit for the
    /// output of the ports in `grant`.
    fn collect(&self, id: u32, run: &mut Run, grant: &[ExecPort], stop: impl Fn(&Run) -> bool) {
        while run.end.is_none() && !stop(run) {
            match self.event() {
                ExecEvent::Started { stream_id } => assert_eq!(stream_id, id),
                ExecEvent::Output { stream_id, port, data } => {
                    assert_eq!(stream_id, id);
                    assert!(!run.eof[port as usize], "output after the end of {port:?}");
                    if grant.contains(&port) {
                        self.session.send_exec_credit(id, port, data.len() as u32).unwrap();
                    }
                    run.out[port as usize].extend(data);
                }
                ExecEvent::Eof { stream_id, port } => {
                    assert_eq!(stream_id, id);
                    run.eof[port as usize] = true;
                }
                end => run.end = Some(end),
            }
        }
    }

    fn finish(self) {
        self.session.close();
        self.guest.join().expect("guest thread").expect("a clean close");
    }
}

fn sh(script: &str) -> ExecRequest {
    ExecRequest {
        argv: ["/bin/sh", "-c", script].map(String::from).to_vec(),
        stdout_credit: 16 * 1024,
        stderr_credit: 16 * 1024,
        ..ExecRequest::default()
    }
}

fn lines(from: u32, to: u32) -> Vec<u8> {
    (from..=to).flat_map(|n| format!("{n}\n").into_bytes()).collect()
}

fn alive(target: &str) -> bool {
    Command::new("/bin/sh")
        .args(["-c", &format!("kill -s 0 -- {target} 2>/dev/null")])
        .status()
        .unwrap()
        .success()
}

#[test]
fn a_paused_port_never_blocks_the_other_and_no_byte_is_lost() {
    let rig = Rig::new();
    let expected = [lines(1, 30_000), lines(30_001, 60_000)];
    for paused in ExecPort::ALL {
        let flowing = ExecPort::ALL[1 - paused as usize];
        let mut request = sh("seq 1 30000 & seq 30001 60000 >&2; wait");
        if paused == ExecPort::Stdout {
            request.stdout_credit = 0;
        } else {
            request.stderr_credit = 0;
        }
        let id = rig.session.open_exec(&request).unwrap();
        assert!(id >= STREAM_EXEC_BASE);
        let mut run = Run::default();
        // The shell holds both pipes until the paused writer finishes, so
        // the flowing port is done by its bytes, not by its end.
        let whole = expected[flowing as usize].len();
        rig.collect(id, &mut run, &[flowing], |run| run.out[flowing as usize].len() >= whole);
        assert_eq!(run.out[flowing as usize], expected[flowing as usize]);
        assert!(run.out[paused as usize].is_empty() && run.end.is_none(), "nothing without credit");

        rig.session.send_exec_credit(id, paused, 16 * 1024).unwrap();
        rig.collect(id, &mut run, &[paused], |_| false);
        assert_eq!(run.out, expected);
        assert_eq!(run.eof, [true; 2]);
        assert_eq!(run.end, Some(ExecEvent::Exit { stream_id: id, code: 0, signal: 0 }));
    }
    assert_eq!(rig.session.exec_count(), 0);
    rig.finish();
}

#[test]
fn stdin_past_the_window_arrives_whole_and_arguments_are_literal() {
    let rig = Rig::new();
    let input = lines(1, 150_000);
    assert!(input.len() > 3 * EXEC_STDIN_WINDOW as usize);
    let request = ExecRequest { argv: vec!["cat".to_string()], stdin_open: true, ..sh("") };
    let id = rig.session.open_exec(&request).unwrap();
    let (mut sent, mut got, mut end) = (0, Vec::new(), None);
    let mut eof_sent = false;
    while end.is_none() {
        while sent < input.len() {
            match rig.session.send_exec_stdin(id, &input[sent..]) {
                Ok(n) => sent += n,
                Err(SendError::Full) => break,
                Err(err) => panic!("{err:?}"),
            }
        }
        if sent == input.len() && !eof_sent {
            rig.session.send_exec_stdin_eof(id).unwrap();
            assert_eq!(rig.session.send_exec_stdin(id, b"late"), Err(SendError::Closed));
            eof_sent = true;
        }
        rig.woken.recv_timeout(STEP).expect("progress");
        while let Some(event) = rig.session.try_exec_event() {
            match event {
                ExecEvent::Output { data, .. } => {
                    rig.session.send_exec_credit(id, ExecPort::Stdout, data.len() as u32).unwrap();
                    got.extend(data);
                }
                ExecEvent::Exit { code, .. } => end = Some(code),
                _ => {}
            }
        }
    }
    assert!(got == input, "{} of {} bytes came back", got.len(), input.len());
    assert_eq!(end, Some(0));

    let literal = ExecRequest { argv: ["printf", "%s|", "a b", "$(echo no)", "*", ";"].map(String::from).to_vec(), ..sh("") };
    let id = rig.session.open_exec(&literal).unwrap();
    let mut run = Run::default();
    rig.collect(id, &mut run, &[], |_| false);
    assert_eq!(run.out[0], b"a b|$(echo no)|*|;|");
    rig.finish();
}

#[test]
fn an_early_stop_signals_the_group_and_discarding_drains() {
    let rig = Rig::new();
    // The reader has enough: no more credit, discard and interrupt.
    let request = ExecRequest { argv: vec!["yes".to_string()], ..sh("") };
    let id = rig.session.open_exec(&request).unwrap();
    let mut run = Run::default();
    rig.collect(id, &mut run, &[], |run| run.out[0].len() >= 2);
    rig.session.discard_exec(id).unwrap();
    rig.session.signal_exec(id, SIGINT).unwrap();
    let mut run = Run::default();
    rig.collect(id, &mut run, &[], |_| false);
    assert!(run.out[0].is_empty(), "discarded output is not reported");
    assert_eq!(run.end, Some(ExecEvent::Exit { stream_id: id, code: 128 + SIGINT, signal: SIGINT }));

    // Discarding alone lets a program that was held back finish.
    let id = rig.session.open_exec(&ExecRequest { stdout_credit: 0, ..sh("seq 1 100000") }).unwrap();
    rig.session.discard_exec(id).unwrap();
    let mut run = Run::default();
    rig.collect(id, &mut run, &[], |_| false);
    assert_eq!(run.end, Some(ExecEvent::Exit { stream_id: id, code: 0, signal: 0 }));

    // A descendant that keeps the pipes open does not hold back the exit.
    let started = Instant::now();
    let id = rig.session.open_exec(&sh("sleep 3 & echo $!")).unwrap();
    let mut run = Run::default();
    rig.collect(id, &mut run, &[], |_| false);
    assert_eq!(run.end, Some(ExecEvent::Exit { stream_id: id, code: 0, signal: 0 }));
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    let sleeper = String::from_utf8(run.out[0].clone()).unwrap();
    assert!(Command::new("/bin/sh").args(["-c", &format!("kill {}", sleeper.trim())]).status().unwrap().success());
    rig.finish();
}

#[test]
fn refusals_and_oversized_requests_leave_the_session_working() {
    let rig = Rig::new();
    for request in [
        ExecRequest { argv: vec!["/nonexistent/program".to_string()], ..sh("") },
        ExecRequest { argv: Vec::new(), ..sh("") },
        ExecRequest { cwd: "relative".to_string(), ..sh("true") },
        ExecRequest { cwd: "/tmp/../etc".to_string(), ..sh("true") },
        ExecRequest { env: vec![("A=B".to_string(), String::new())], ..sh("true") },
    ] {
        let id = rig.session.open_exec(&request).unwrap();
        match rig.event() {
            ExecEvent::Refused { stream_id, reason } => assert!(stream_id == id && !reason.is_empty()),
            other => panic!("{request:?} gave {other:?}"),
        }
    }
    let huge = ExecRequest { cwd: "x".repeat(makepad_agent_vm_proto::MAX_EXEC_ARG_BYTES + 1), ..sh("") };
    assert_eq!(rig.session.open_exec(&huge), Err(SendError::TooLarge));
    let id = rig.session.open_exec(&sh("exit 7")).unwrap();
    assert_eq!(rig.session.signal_exec(id, 65), Err(SendError::TooLarge));
    let mut run = Run::default();
    rig.collect(id, &mut run, &[], |_| false);
    assert_eq!(run.end, Some(ExecEvent::Exit { stream_id: id, code: 7, signal: 0 }));
    rig.finish();
}

#[test]
fn a_dropped_transport_reports_unknown_and_ends_the_group() {
    let rig = Rig::new();
    let id = rig.session.open_exec(&sh("sleep 30 & echo $$; wait")).unwrap();
    let mut run = Run::default();
    rig.collect(id, &mut run, &[], |run| run.out[0].ends_with(b"\n"));
    let leader: i32 = String::from_utf8(run.out[0].clone()).unwrap().trim().parse().unwrap();
    assert!(alive(&format!("-{leader}")), "the program leads its own group");

    rig.wire.shutdown(Shutdown::Both).unwrap();
    rig.collect(id, &mut run, &[], |_| false);
    assert_eq!(run.end, Some(ExecEvent::Unknown { stream_id: id }));
    assert_eq!(rig.session.open_exec(&sh("true")), Err(SendError::Closed));
    assert_eq!(rig.session.send_exec_stdin(id, b"x"), Err(SendError::Closed));
    assert_eq!(rig.session.try_exec_event(), None, "nothing is retried");

    let _ = rig.guest.join().expect("guest thread");
    // Collected before the guest loop returned: not even a zombie is left.
    assert!(!alive(&leader.to_string()), "the program was collected");
    let deadline = Instant::now() + STEP;
    while alive(&format!("-{leader}")) {
        assert!(Instant::now() < deadline, "the group outlived the transport");
        std::thread::yield_now();
    }
}

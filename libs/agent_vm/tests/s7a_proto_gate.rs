//! The host session's resume gate and accel routing against a scripted
//! guest over loopback TCP: the frames a soft VM clone's PID 1 sends.

use makepad_agent_vm::proto::io::{read_frame, write_frame};
use makepad_agent_vm::proto::{
    AccelEventKind, AccelOpen, AccelTarget, Frame, FrameDecoder, Message, MAX_DATA_CHUNK, STREAM_ACCEL_BASE,
    STREAM_CONTROL, STREAM_PROXY_BASE,
};
use makepad_agent_vm::proxy::{EgressProxy, ProxyPolicy};
use makepad_agent_vm::supervisor::{
    AccelHandler, AccelOpenRequest, AccelSink, HostEvent, HostSession, HostTransport, SendError, SessionEvent,
    SpawnRequest, MAX_ACCEL_STREAMS, MAX_PROXY_STREAMS, NOT_RESUMED,
};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A failing test must end, not hang.
const STEP: Duration = Duration::from_secs(20);

/// What the session asked of the accel handler.
#[derive(Debug, PartialEq)]
enum Call {
    Open(u32, AccelOpenRequest),
    Credit(u32, u32),
    Cancel(u32),
}

/// Records every call, keeps the sinks, refuses runs whose first argument
/// is `refuse`.
struct Recorder {
    calls: Mutex<Sender<Call>>,
    sinks: Mutex<Vec<AccelSink>>,
}

impl AccelHandler for Recorder {
    fn open(&self, stream_id: u32, request: AccelOpenRequest, sink: AccelSink) -> bool {
        let accept = request.args.first().map(String::as_str) != Some("refuse");
        self.sinks.lock().unwrap().push(sink);
        self.calls.lock().unwrap().send(Call::Open(stream_id, request)).unwrap();
        accept
    }
    fn credit(&self, stream_id: u32, bytes: u32) {
        self.calls.lock().unwrap().send(Call::Credit(stream_id, bytes)).unwrap();
    }
    fn cancel(&self, stream_id: u32) {
        self.calls.lock().unwrap().send(Call::Cancel(stream_id)).unwrap();
    }
}

struct Rig {
    session: HostSession,
    guest: TcpStream,
    decoder: FrameDecoder,
    woken: Receiver<()>,
}

impl Rig {
    /// A session on loopback TCP; with `held`, its writer is held ([`Held`]).
    fn start(gated: bool, accel: Option<Arc<dyn AccelHandler>>, held: Option<Hold>) -> Rig {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let guest = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (host_end, _) = listener.accept().unwrap();
        guest.set_read_timeout(Some(STEP)).unwrap();
        let (wake_tx, woken) = channel();
        let wake_tx = Mutex::new(wake_tx);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().unwrap().send(());
        });
        let mut transport = HostTransport::from_tcp(host_end.try_clone().unwrap()).unwrap();
        if let Some(hold) = held {
            transport.writer = Box::new(Held(Some(hold), host_end));
        }
        let proxy = Arc::new(EgressProxy::new(ProxyPolicy::deny_all()));
        let session = if gated {
            HostSession::start_with_resume_gate(transport, proxy, wake, accel).unwrap()
        } else {
            HostSession::start(transport, proxy, wake).unwrap()
        };
        Rig { session, guest, decoder: FrameDecoder::new(), woken }
    }

    /// The guest sends a frame.
    fn send(&mut self, stream_id: u32, message: Message) {
        write_frame(&mut self.guest, stream_id, &message).unwrap();
    }

    /// The next frame the host sent the guest.
    fn next(&mut self) -> Frame {
        read_frame(&mut self.guest, &mut self.decoder).unwrap().expect("a frame from the host")
    }

    fn expect(&mut self, stream_id: u32, message: Message) {
        let frame = self.next();
        assert_eq!((frame.stream_id, frame.message), (stream_id, message));
    }

    /// The next host event, waiting for the wake-up that announces it.
    fn host_event(&self) -> HostEvent {
        loop {
            if let Some(event) = self.session.try_event() {
                return event;
            }
            self.woken.recv_timeout(STEP).expect("a host event");
        }
    }

    /// The next session event, waiting for the wake-up that announces it.
    fn session_event(&self) -> SessionEvent {
        loop {
            if let Some(event) = self.session.try_session_event() {
                return event;
            }
            self.woken.recv_timeout(STEP).expect("a session event");
        }
    }
}

fn accel_open(args: &[&str]) -> Message {
    Message::AccelOpen(AccelOpen {
        tool: 1,
        cwd_ino: 1,
        args: args.iter().map(|a| a.to_string()).collect(),
        targets: vec![AccelTarget { ino: 9, display: "src".to_string() }],
        stdin_is_tty: false,
        stdout_is_tty: true,
        stdin_is_pipe_or_file: false,
        locale: "C.UTF-8".to_string(),
        has_external_ignore_cfg: false,
        initial_credit: 65536,
    })
}

fn fallback() -> Message {
    Message::AccelEvent(AccelEventKind::Fallback)
}

#[test]
fn proto_resume_handshake_gate_and_accel_mux() {
    let (calls_tx, calls) = channel();
    let recorder = Arc::new(Recorder { calls: Mutex::new(calls_tx), sinks: Mutex::new(Vec::new()) });
    let mut rig = Rig::start(true, Some(recorder.clone()), None);
    let call = || calls.recv_timeout(STEP).expect("an accel handler call");
    let spawn = SpawnRequest { bin: "/bin/sh".to_string(), cols: 80, rows: 24, ..SpawnRequest::default() };

    // Frame #1 is the seed.
    let entropy = [0x5a; 64];
    let epoch_ns = 1_765_000_000_000_000_000;
    rig.session.send_resume_seed(entropy, epoch_ns, 7).unwrap();
    rig.expect(STREAM_CONTROL, Message::ResumeSeed { entropy, epoch_ns, generation: 7 });

    // The gate is closed: mounts, agents and input wait, as for a full queue.
    assert!(rig.session.awaiting_resume());
    assert_eq!(rig.session.mount_workspace("workspace", "/workspace", false), Err(SendError::Full));
    assert_eq!(rig.session.spawn_agent(1, &spawn), Err(SendError::Full));
    assert_eq!(rig.session.pty_input(1, b"ls\n"), Err(SendError::Full));
    // The clock may be synced before the gate opens.
    rig.session.send_clock_sync(epoch_ns + 1).unwrap();
    rig.expect(STREAM_CONTROL, Message::ClockSync { epoch_ns: epoch_ns + 1 });
    // The guest's network and accel requests are refused.
    rig.send(STREAM_PROXY_BASE, Message::ProxyConnect { host: "api.example.com".to_string(), port: 443 });
    rig.expect(STREAM_PROXY_BASE, Message::ProxyConnectAck { ok: false, reason: NOT_RESUMED.to_string() });
    assert_eq!(rig.session.proxy_stream_count(), 0);
    rig.send(STREAM_ACCEL_BASE, accel_open(&["foo"]));
    rig.expect(STREAM_ACCEL_BASE, fallback());

    // TemplateReady is reported once.
    assert!(!rig.session.template_ready());
    rig.send(STREAM_CONTROL, Message::TemplateReady);
    rig.send(STREAM_CONTROL, Message::TemplateReady);
    assert_eq!(rig.session_event(), SessionEvent::TemplateReady);
    assert!(rig.session.template_ready());

    // A stale generation is ignored; an unseeded RNG keeps the gate shut.
    rig.send(STREAM_CONTROL, Message::ResumeAck { generation: 6, clock_ok: true, rng_ok: true });
    rig.send(STREAM_CONTROL, Message::ResumeAck { generation: 7, clock_ok: true, rng_ok: false });
    assert_eq!(rig.session_event(), SessionEvent::ResumeAck { generation: 7, clock_ok: true, rng_ok: false });
    assert!(rig.session.awaiting_resume(), "rng_ok = false keeps the gate closed");
    assert_eq!(rig.session.spawn_agent(1, &spawn), Err(SendError::Full));

    // A new seed and its acknowledgement with a seeded RNG open the gate.
    rig.session.send_resume_seed([0xa5; 64], epoch_ns + 2, 8).unwrap();
    rig.expect(STREAM_CONTROL, Message::ResumeSeed { entropy: [0xa5; 64], epoch_ns: epoch_ns + 2, generation: 8 });
    rig.send(STREAM_CONTROL, Message::ResumeAck { generation: 8, clock_ok: false, rng_ok: true });
    assert_eq!(rig.session_event(), SessionEvent::ResumeAck { generation: 8, clock_ok: false, rng_ok: true });
    assert!(!rig.session.awaiting_resume());
    // A generation not above every seed's before is refused: nothing goes
    // out and the gate stays as it was.
    for reused in [8, 7, 0] {
        assert_eq!(rig.session.send_resume_seed([0; 64], epoch_ns, reused), Err(SendError::Full), "generation {reused}");
    }
    assert!(!rig.session.awaiting_resume(), "a refused seed closes nothing");

    // Now the workspace mounts and agents start; only asked-for acks on the
    // control stream count.
    rig.session.mount_workspace("workspace", "/workspace", true).unwrap();
    let mount = Message::MountWorkspace { tag: "workspace".to_string(), target: "/workspace".to_string(), read_only: true };
    rig.expect(STREAM_CONTROL, mount);
    rig.send(5, Message::MountAck { ok: false, reason: "off the control stream".to_string() });
    rig.send(STREAM_CONTROL, Message::MountAck { ok: true, reason: String::new() });
    rig.send(STREAM_CONTROL, Message::MountAck { ok: false, reason: "unasked".to_string() });
    assert_eq!(rig.session_event(), SessionEvent::MountAck { ok: true, reason: String::new() });
    rig.session.spawn_agent(1, &spawn).unwrap();
    assert!(matches!(rig.next().message, Message::SpawnAgent { .. }));
    rig.session.pty_input(1, b"ls\n").unwrap();
    rig.expect(1, Message::PtyIn { data: b"ls\n".to_vec() });
    // The guest's connections reach the egress proxy (which denies all here).
    rig.send(STREAM_PROXY_BASE + 1, Message::ProxyConnect { host: "api.example.com".to_string(), port: 443 });
    let ack = rig.next();
    assert_eq!(ack.stream_id, STREAM_PROXY_BASE + 1);
    assert!(matches!(&ack.message, Message::ProxyConnectAck { ok: false, reason } if reason != NOT_RESUMED), "{ack:?}");
    assert_eq!(rig.session.try_session_event(), None, "the unasked mount ack was dropped");
    // Proxied connections live below the accel range only.
    let outside = Message::ProxyConnectAck { ok: false, reason: "stream id outside the proxy range".to_string() };
    for id in [STREAM_ACCEL_BASE + 9, 3] {
        rig.send(id, Message::ProxyConnect { host: "api.example.com".to_string(), port: 443 });
        rig.expect(id, outside.clone());
    }

    // Accel runs: only ids from STREAM_ACCEL_BASE up.
    rig.send(0x50, accel_open(&["foo"]));
    rig.expect(0x50, fallback());
    let a = STREAM_ACCEL_BASE + 1;
    rig.send(a, accel_open(&["-n", "foo"]));
    let Call::Open(id, request) = call() else { panic!("an open") };
    assert_eq!(id, a);
    assert_eq!(request.args, ["-n", "foo"]);
    assert_eq!(request.targets, [AccelTarget { ino: 9, display: "src".to_string() }]);
    assert!(request.stdout_is_tty && request.initial_credit == 65536 && request.locale == "C.UTF-8");
    assert_eq!(rig.session.accel_stream_count(), 1);
    let sink_of = |n: usize| recorder.sinks.lock().unwrap()[n].clone();
    let sink = sink_of(0);
    sink.send(AccelEventKind::Stdout(b"src/lib.rs:1:foo\n".to_vec())).unwrap();
    rig.expect(a, Message::AccelEvent(AccelEventKind::Stdout(b"src/lib.rs:1:foo\n".to_vec())));
    // Output longer than one frame is split.
    sink.send(AccelEventKind::Stdout(vec![b'x'; MAX_DATA_CHUNK + 10])).unwrap();
    rig.expect(a, Message::AccelEvent(AccelEventKind::Stdout(vec![b'x'; MAX_DATA_CHUNK])));
    rig.expect(a, Message::AccelEvent(AccelEventKind::Stdout(vec![b'x'; 10])));
    rig.send(a, Message::AccelCredit { bytes: 17 });
    assert_eq!(call(), Call::Credit(a, 17));
    // A second run, cancelled by the guest (its reader went away).
    let b = STREAM_ACCEL_BASE + 2;
    rig.send(b, accel_open(&["bar"]));
    assert!(matches!(call(), Call::Open(id, _) if id == b));
    let old_b = sink_of(1);
    rig.send(b, Message::AccelCancel);
    assert_eq!(call(), Call::Cancel(b));
    assert_eq!(old_b.send(AccelEventKind::Stdout(b"late".to_vec())), Err(SendError::Closed));
    assert!(!old_b.is_open() && sink.is_open());
    // The guest reuses b for a new run: the old run's late sends never
    // reach it, the new run's own sink does.
    rig.send(b, accel_open(&["again"]));
    assert!(matches!(call(), Call::Open(id, _) if id == b));
    let new_b = sink_of(2);
    assert_eq!(old_b.send(AccelEventKind::Stdout(b"stale".to_vec())), Err(SendError::Closed));
    new_b.send(AccelEventKind::Done(1)).unwrap();
    rig.expect(b, Message::AccelEvent(AccelEventKind::Done(1)));
    // Done ends a run: nothing more goes out on it, and credit is ignored.
    sink.send(AccelEventKind::Done(0)).unwrap();
    rig.expect(a, Message::AccelEvent(AccelEventKind::Done(0)));
    assert_eq!(sink.send(AccelEventKind::Stderr(b"late".to_vec())), Err(SendError::Closed));
    assert_eq!(rig.session.accel_stream_count(), 0);
    // A run the handler refuses falls back.
    let c = STREAM_ACCEL_BASE + 3;
    rig.send(c, accel_open(&["refuse"]));
    assert!(matches!(call(), Call::Open(id, _) if id == c));
    rig.expect(c, fallback());
    // Credit for a run that ended reaches nobody: the next call the handler
    // sees is the open read after it.
    rig.send(a, Message::AccelCredit { bytes: 1 });
    let d = STREAM_ACCEL_BASE + 4;
    rig.send(d, accel_open(&["baz"]));
    assert!(matches!(call(), Call::Open(id, _) if id == d));
    let sink_d = sink_of(4);

    // A new seed closes the gate again until its own ack, on the control
    // stream, reports a seeded RNG.
    rig.session.send_resume_seed([0x3c; 64], epoch_ns + 3, 9).unwrap();
    assert!(rig.session.awaiting_resume(), "a reseed closes the gate before it goes out");
    assert_eq!(rig.session.spawn_agent(2, &spawn), Err(SendError::Full));
    rig.expect(STREAM_CONTROL, Message::ResumeSeed { entropy: [0x3c; 64], epoch_ns: epoch_ns + 3, generation: 9 });
    assert_eq!(rig.session.send_resume_seed([0; 64], epoch_ns, 9), Err(SendError::Full), "the pending generation again");
    rig.send(STREAM_PROXY_BASE + 2, Message::ProxyConnect { host: "api.example.com".to_string(), port: 443 });
    rig.expect(STREAM_PROXY_BASE + 2, Message::ProxyConnectAck { ok: false, reason: NOT_RESUMED.to_string() });
    rig.send(STREAM_ACCEL_BASE + 5, accel_open(&["gated"]));
    rig.expect(STREAM_ACCEL_BASE + 5, fallback());
    // The guest's pong behind a stray ack proves the host read the ack.
    rig.send(1, Message::ResumeAck { generation: 9, clock_ok: true, rng_ok: true });
    rig.send(STREAM_CONTROL, Message::ControlPong { seq: 41, uptime_ms: 1 });
    assert_eq!(rig.host_event(), HostEvent::Pong { seq: 41, uptime_ms: 1 });
    assert!(rig.session.awaiting_resume(), "an ack off the control stream opens nothing");
    rig.send(STREAM_CONTROL, Message::ResumeAck { generation: 9, clock_ok: true, rng_ok: true });
    assert_eq!(rig.session_event(), SessionEvent::ResumeAck { generation: 9, clock_ok: true, rng_ok: true });
    assert!(!rig.session.awaiting_resume());

    // Closing the session cancels every run still open.
    rig.session.close();
    assert_eq!(call(), Call::Cancel(d));
    assert!(calls.try_recv().is_err(), "nothing else was called (the stale credit included)");
    assert_eq!(sink_d.send(AccelEventKind::Done(0)), Err(SendError::Closed));

    // `start` opens no gate and, without a handler, falls every run back.
    let mut rig = Rig::start(false, None, None);
    assert!(!rig.session.awaiting_resume());
    rig.session.spawn_agent(1, &spawn).unwrap();
    assert!(matches!(rig.next().message, Message::SpawnAgent { .. }));
    rig.send(STREAM_ACCEL_BASE, accel_open(&["foo"]));
    rig.expect(STREAM_ACCEL_BASE, fallback());
}

#[test]
fn no_frame_an_earlier_run_queued_reaches_the_next_run_on_its_id() {
    use AccelEventKind::{Done, Stdout};
    let (calls_tx, calls) = channel();
    let recorder = Arc::new(Recorder { calls: Mutex::new(calls_tx), sinks: Mutex::new(Vec::new()) });
    // The writer sends the seed, then holds an unrelated ping on the wire:
    // every frame after it is taken into the host's queue and stays there
    // until the guest has let go of its ids and opened them anew.
    let (hold, release, entered) = Hold::after(1);
    let mut rig = Rig::start(true, Some(recorder.clone()), Some(hold));
    let call = || calls.recv_timeout(STEP).expect("an accel handler call");
    let sink = |n: usize| recorder.sinks.lock().unwrap()[n].clone();
    let open = |rig: &mut Rig, id: u32, arg: &str| {
        rig.send(id, accel_open(&[arg]));
        assert!(matches!(call(), Call::Open(got, _) if got == id));
    };
    rig.session.send_resume_seed([1; 64], 1, 1).unwrap();
    rig.expect(STREAM_CONTROL, Message::ResumeSeed { entropy: [1; 64], epoch_ns: 1, generation: 1 });
    rig.send(STREAM_CONTROL, Message::ResumeAck { generation: 1, clock_ok: true, rng_ok: true });
    assert!(matches!(rig.session_event(), SessionEvent::ResumeAck { rng_ok: true, .. }));
    rig.session.ping(1).unwrap();
    entered.recv_timeout(STEP).expect("the writer holds the ping");
    let (a, b, c, d) = (STREAM_ACCEL_BASE + 1, STREAM_ACCEL_BASE + 2, STREAM_ACCEL_BASE + 3, STREAM_ACCEL_BASE + 4);
    // a: run 1 ends (its Done queued) before the guest cancels and reopens.
    open(&mut rig, a, "x");
    sink(0).send(Stdout(b"1".to_vec())).unwrap();
    sink(0).send(Done(0)).unwrap();
    rig.send(a, Message::AccelCancel);
    open(&mut rig, a, "x");
    // b: run 1 is still open when the guest cancels it.
    open(&mut rig, b, "x");
    sink(2).send(Stdout(vec![b'1'; 4 * MAX_DATA_CHUNK])).unwrap();
    rig.send(b, Message::AccelCancel);
    assert_eq!(call(), Call::Cancel(b));
    open(&mut rig, b, "x");
    // c: the guest opens the id anew, no cancel, after run 1's Done.
    open(&mut rig, c, "x");
    sink(4).send(Done(0)).unwrap();
    open(&mut rig, c, "x");
    // d: run 1 is refused; its queued fallback goes when the id is reopened.
    open(&mut rig, d, "refuse");
    open(&mut rig, d, "x");
    // After the ping only the new runs' frames go out, then a ping sent now.
    let second = [(1, a, Stdout(b"2".to_vec())), (1, a, Done(7)), (3, b, Done(8)), (5, c, Done(9)), (7, d, Done(10))];
    for (n, _, event) in &second {
        sink(*n).send(event.clone()).unwrap();
    }
    rig.session.ping(5).unwrap();
    release.send(()).unwrap();
    rig.expect(STREAM_CONTROL, Message::ControlPing { seq: 1 });
    for (_, id, event) in second {
        rig.expect(id, Message::AccelEvent(event));
    }
    rig.expect(STREAM_CONTROL, Message::ControlPing { seq: 5 });
}

#[test]
fn an_id_reopened_while_its_frame_is_on_the_wire_ends_the_session() {
    let (calls_tx, calls) = channel();
    let recorder = Arc::new(Recorder { calls: Mutex::new(calls_tx), sinks: Mutex::new(Vec::new()) });
    // The writer sends the seed, then holds run 1's first frame mid-write.
    let (hold, release, entered) = Hold::after(1);
    let mut rig = Rig::start(true, Some(recorder.clone()), Some(hold));
    let call = || calls.recv_timeout(STEP).expect("an accel handler call");
    rig.session.send_resume_seed([1; 64], 1, 1).unwrap();
    rig.expect(STREAM_CONTROL, Message::ResumeSeed { entropy: [1; 64], epoch_ns: 1, generation: 1 });
    rig.send(STREAM_CONTROL, Message::ResumeAck { generation: 1, clock_ok: true, rng_ok: true });
    assert!(matches!(rig.session_event(), SessionEvent::ResumeAck { rng_ok: true, .. }));
    let a = STREAM_ACCEL_BASE + 1;
    rig.send(a, accel_open(&["one"]));
    assert!(matches!(call(), Call::Open(id, _) if id == a));
    recorder.sinks.lock().unwrap()[0].send(AccelEventKind::Stdout(b"1".to_vec())).unwrap();
    entered.recv_timeout(STEP).expect("the writer holds run 1's frame");
    // Bytes already going out cannot be taken back: reopening the id now
    // fails closed instead of handing them to run 2.
    rig.send(a, Message::AccelCancel);
    rig.send(a, accel_open(&["two"]));
    assert_eq!(call(), Call::Cancel(a));
    assert!(matches!(rig.host_event(), HostEvent::Closed { .. }), "the session ended");
    assert!(rig.session.is_closed());
    assert!(calls.try_recv().is_err(), "run 2 was never opened");
    drop(release);
}

/// How a rig's writer is held: it writes `pass` times, then says so on
/// `entered` as it starts the next write and holds it until `release` is
/// sent to (or dropped); after that it writes everything through.
struct Hold {
    pass: usize,
    release: Receiver<()>,
    entered: Sender<()>,
}

impl Hold {
    /// A hold after `pass` writes, its release and where it says it holds.
    fn after(pass: usize) -> (Hold, Sender<()>, Receiver<()>) {
        let ((release_tx, release), (entered, entered_rx)) = (channel(), channel());
        (Hold { pass, release, entered }, release_tx, entered_rx)
    }
}

/// A transport writer held as its [`Hold`] says.
struct Held(Option<Hold>, TcpStream);

impl std::io::Write for Held {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            Some(hold) if hold.pass > 0 => hold.pass -= 1,
            Some(_) => {
                let hold = self.0.take().unwrap();
                let _ = hold.entered.send(());
                let _ = hold.release.recv();
            }
            None => {}
        }
        self.1.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.1.flush()
    }
}

/// A transport writer that never gets its first frame out; it says so on
/// its second field as it starts.
struct Stuck(Receiver<()>, Sender<()>);

impl std::io::Write for Stuck {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        let _ = self.1.send(());
        let _ = self.0.recv();
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_full_queue_refuses_the_seed_and_an_unread_guest_is_hung_up_on() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut guest = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (host_end, _) = listener.accept().unwrap();
    let closer = host_end.try_clone().unwrap();
    let ((unstick, stuck), (entered_tx, entered)) = (channel::<()>(), channel());
    let transport = HostTransport {
        reader: Box::new(host_end),
        writer: Box::new(Stuck(stuck, entered_tx)),
        closer: Box::new(move || drop(closer.shutdown(std::net::Shutdown::Both))),
    };
    let proxy = Arc::new(EgressProxy::new(ProxyPolicy::deny_all()));
    let session = HostSession::start(transport, proxy, Arc::new(|| {})).unwrap();
    // The writer takes the first ping and holds it; only then does the
    // command queue fill behind it, so nothing it frees later makes room.
    session.ping(0).unwrap();
    entered.recv_timeout(STEP).expect("the writer holds the first ping");
    assert!((1..).take_while(|&seq| session.ping(seq).is_ok()).count() > 0);
    assert_eq!(session.send_resume_seed([1; 64], 1, 1), Err(SendError::Full));
    assert!(!session.awaiting_resume(), "a seed that was not queued closes nothing");
    // The guest keeps asking, each time on a new id (an id opened anew drops
    // the answer still queued on it), and reads nothing: past the room kept
    // for its answers the host shuts the transport down at once.
    let asks = MAX_PROXY_STREAMS + MAX_ACCEL_STREAMS + 1;
    let mut ask = |id: usize| write_frame(&mut guest, STREAM_ACCEL_BASE + id as u32, &accel_open(&["x"])).is_ok();
    assert_eq!((0..asks).take_while(|&id| ask(id)).count(), asks);
    guest.set_read_timeout(Some(STEP)).unwrap();
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    let hung_up = std::io::Read::read(&mut guest, &mut [0u8; 1]);
    let closed = |kind| matches!(kind, BrokenPipe | ConnectionReset | ConnectionAborted | UnexpectedEof);
    assert!(matches!(&hung_up, Ok(0)) || hung_up.as_ref().is_err_and(|e| closed(e.kind())), "a hang-up, not a timeout: {hung_up:?}");
    drop(unstick);
}

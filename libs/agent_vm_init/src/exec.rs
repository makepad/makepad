//! Non-PTY execs (`exec_pipes_v1`): a program with its own process group,
//! a pipe for each standard stream, and credit on every one of them.
//!
//! The transport's reader never waits here: it starts the program, records
//! what the host said and wakes the exec's own thread. That thread polls the
//! pipes, reads a port only while it has credit (so a stalled port holds back
//! its own writer and nothing else), writes stdin without blocking and
//! returns its credit as the program takes it. `ExecExit` is the last frame:
//! it goes once the program was collected and both ports ended.

use crate::mux::{lock, FrameSink};
use crate::sys;
use makepad_agent_vm_proto::{
    Message, EXEC_PORT_STDERR, EXEC_PORT_STDIN, EXEC_PORT_STDOUT, EXEC_STDIN_WINDOW, MAX_DATA_CHUNK,
    MAX_EXEC_REASON, SIGKILL, SIGTERM, STREAM_EXEC_BASE,
};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Execs one guest runs at once; further ones are refused.
pub const MAX_EXEC_STREAMS: usize = 256;

/// How long a port may stay silent after the program ended before it is
/// closed. Only a descendant that keeps the pipe open gets that far.
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(500);

/// How long `SIGTERM` has, once the host is gone, before `SIGKILL`.
const ABORT_GRACE: Duration = Duration::from_millis(200);

/// What to start, with its whole environment already decided.
#[derive(Clone, Debug)]
pub struct ExecSpec {
    /// The program and its arguments, taken literally: no shell.
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub stdin_open: bool,
    pub stdout_credit: u32,
    pub stderr_credit: u32,
}

/// What the reader and the waiter left for the exec's thread.
#[derive(Default)]
struct Inbox {
    /// Stdout and stderr bytes the host will take.
    credit: [u64; 2],
    stdin: VecDeque<Vec<u8>>,
    /// Stdin bytes received whose credit has not gone back.
    held: usize,
    stdin_eof: bool,
    abort: bool,
    /// `(code, signal)` once the program was collected.
    exit: Option<(i32, i32)>,
}

struct Exec {
    pid: i32,
    reaped: AtomicBool,
    inbox: Mutex<Inbox>,
    exited: Condvar,
    /// Written to (never waiting) to end the thread's poll.
    wake: UnixStream,
}

impl Exec {
    fn wake(&self) {
        // A full socket already holds a wake-up.
        let _ = (&self.wake).write(&[1]);
    }

    /// Signals the program's process group. Once the program was collected
    /// its pid alone is never signalled: it may be another process by then.
    fn signal(&self, signum: i32) {
        let _ = if self.reaped.load(Ordering::SeqCst) {
            sys::signal_group_only(self.pid, signum)
        } else {
            sys::signal_group(self.pid, signum)
        };
    }

    fn abort(&self) {
        lock(&self.inbox).abort = true;
        self.wake();
    }

    fn wait_exit(&self, patience: Option<Duration>) {
        let inbox = lock(&self.inbox);
        let running = |inbox: &mut Inbox| inbox.exit.is_none();
        match patience {
            Some(patience) => drop(self.exited.wait_timeout_while(inbox, patience, running)),
            None => drop(self.exited.wait_while(inbox, running)),
        }
    }

    /// Ends the whole group and returns once the program was collected.
    fn kill_and_collect(&self) {
        self.signal(SIGTERM);
        self.wait_exit(Some(ABORT_GRACE));
        self.signal(SIGKILL);
        self.wait_exit(None);
    }
}

type Table = Arc<Mutex<HashMap<u32, Arc<Exec>>>>;

/// The execs that run, by the stream each one talks on.
#[derive(Default)]
pub struct Execs {
    table: Table,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

fn refusal(mut reason: String) -> Message {
    let mut end = reason.len().min(MAX_EXEC_REASON);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason.truncate(end);
    Message::ExecAck { ok: false, reason }
}

fn check(spec: &ExecSpec) -> Result<(), String> {
    if spec.argv.first().is_none_or(|program| program.is_empty()) {
        return Err("no program named".to_string());
    }
    let cwd: &Path = &spec.cwd;
    if !cwd.is_absolute() || cwd.components().any(|part| part == Component::ParentDir) {
        return Err(format!("the working directory {cwd:?} is not an absolute path without `..`"));
    }
    if !cwd.is_dir() {
        return Err(format!("the working directory {cwd:?} is not a directory"));
    }
    if spec.env.iter().any(|(key, _)| key.is_empty() || key.contains('=')) {
        return Err("an environment variable has no valid name".to_string());
    }
    Ok(())
}

impl Execs {
    /// Starts the program and answers `ExecAck`; an error is the sink's (the
    /// transport is gone). Never waits on the transport's writer.
    pub fn open(&self, stream_id: u32, spec: ExecSpec, sink: &FrameSink) -> io::Result<()> {
        let taken = {
            let table = lock(&self.table);
            if stream_id < STREAM_EXEC_BASE {
                Some("the stream id is outside the exec range")
            } else if table.contains_key(&stream_id) {
                Some("an exec already runs on this stream")
            } else if table.len() >= MAX_EXEC_STREAMS {
                Some("too many programs are running")
            } else {
                None
            }
        };
        if let Some(reason) = taken {
            return sink.send_urgent(stream_id, &refusal(reason.to_string()));
        }
        match check(&spec).and_then(|()| start(&spec).map_err(|err| format!("cannot start {:?}: {err}", spec.argv[0]))) {
            Ok(running) => {
                // Queued before the thread exists: no output precedes it.
                let acked = sink.send_urgent(stream_id, &Message::ExecAck { ok: true, reason: String::new() });
                self.serve(stream_id, running, sink.clone());
                acked
            }
            Err(reason) => sink.send_urgent(stream_id, &refusal(reason)),
        }
    }

    fn serve(&self, stream_id: u32, running: Running, sink: FrameSink) {
        let Running { exec, child, pipes } = running;
        lock(&self.table).insert(stream_id, exec.clone());
        let waiting = exec.clone();
        std::thread::spawn(move || collect(&waiting, child));
        let table = self.table.clone();
        let thread = std::thread::spawn(move || {
            if pump(&exec, stream_id, &sink, pipes).is_err() {
                exec.kill_and_collect();
                lock(&table).remove(&stream_id);
                return;
            }
            let (code, signal) = lock(&exec.inbox).exit.unwrap_or((-1, 0));
            lock(&table).remove(&stream_id);
            let _ = sink.send(stream_id, &Message::ExecExit { code, signal });
        });
        let mut threads = lock(&self.threads);
        threads.retain(|thread| !thread.is_finished());
        threads.push(thread);
    }

    fn with(&self, stream_id: u32, op: impl FnOnce(&Exec)) {
        let exec = lock(&self.table).get(&stream_id).cloned();
        if let Some(exec) = exec {
            op(&exec);
            exec.wake();
        }
    }

    /// Queues stdin bytes. A host that sends past its window loses the exec:
    /// the guest holds no more than the window.
    pub fn stdin(&self, stream_id: u32, data: Vec<u8>) {
        self.with(stream_id, |exec| {
            let mut inbox = lock(&exec.inbox);
            if inbox.stdin_eof || data.is_empty() {
                return;
            }
            if inbox.held + data.len() > EXEC_STDIN_WINDOW as usize {
                drop(inbox);
                exec.signal(SIGKILL);
                return;
            }
            inbox.held += data.len();
            inbox.stdin.push_back(data);
        });
    }

    pub fn stdin_eof(&self, stream_id: u32) {
        self.with(stream_id, |exec| lock(&exec.inbox).stdin_eof = true);
    }

    pub fn credit(&self, stream_id: u32, port: u8, bytes: u32) {
        let index = match port {
            EXEC_PORT_STDOUT => 0,
            EXEC_PORT_STDERR => 1,
            _ => return,
        };
        self.with(stream_id, |exec| {
            let mut inbox = lock(&exec.inbox);
            inbox.credit[index] = inbox.credit[index].saturating_add(u64::from(bytes));
        });
    }

    pub fn signal(&self, stream_id: u32, signum: i32) {
        self.with(stream_id, |exec| exec.signal(signum));
    }

    /// The host is gone: every group is ended and every program collected.
    /// The sink is closed first, so no thread waits on it.
    pub fn stop(&self) {
        for exec in lock(&self.table).values() {
            exec.abort();
        }
        for thread in lock(&self.threads).drain(..) {
            let _ = thread.join();
        }
    }
}

struct Pipes {
    stdin: Option<File>,
    /// Stdout and stderr, `None` once ended.
    outputs: [Option<File>; 2],
    woken: UnixStream,
}

struct Running {
    exec: Arc<Exec>,
    child: Child,
    pipes: Pipes,
}

/// The parent's end of a pipe, made non-blocking.
fn pipe_end(end: Option<impl Into<OwnedFd>>) -> io::Result<Option<File>> {
    let Some(end) = end else { return Ok(None) };
    let file = File::from(end.into());
    sys::set_nonblocking(file.as_raw_fd())?;
    Ok(Some(file))
}

fn start(spec: &ExecSpec) -> io::Result<Running> {
    let (woken, wake) = UnixStream::pair()?;
    woken.set_nonblocking(true)?;
    wake.set_nonblocking(true)?;
    let mut command = Command::new(&spec.argv[0]);
    command
        .args(&spec.argv[1..])
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(&spec.cwd)
        .stdin(if spec.stdin_open { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sys::make_group_leader(&mut command);
    let mut child = command.spawn()?;
    let ends = (|| {
        Ok::<_, io::Error>(Pipes {
            stdin: pipe_end(child.stdin.take())?,
            outputs: [pipe_end(child.stdout.take())?, pipe_end(child.stderr.take())?],
            woken,
        })
    })();
    let pipes = match ends {
        Ok(pipes) => pipes,
        Err(err) => {
            let _ = sys::signal_group(child.id() as i32, SIGKILL);
            let _ = child.wait();
            return Err(err);
        }
    };
    let inbox = Inbox {
        credit: [u64::from(spec.stdout_credit), u64::from(spec.stderr_credit)],
        stdin_eof: !spec.stdin_open,
        ..Inbox::default()
    };
    let exec = Arc::new(Exec {
        pid: child.id() as i32,
        reaped: AtomicBool::new(false),
        inbox: Mutex::new(inbox),
        exited: Condvar::new(),
        wake,
    });
    Ok(Running { exec, child, pipes })
}

/// Collects the program and records how it ended.
fn collect(exec: &Exec, mut child: Child) {
    let exit = match child.wait() {
        Ok(status) => match status.signal() {
            Some(signal) => (128 + signal, signal),
            None => (status.code().unwrap_or(-1), 0),
        },
        Err(_) => (-1, 0),
    };
    exec.reaped.store(true, Ordering::SeqCst);
    lock(&exec.inbox).exit = Some(exit);
    exec.exited.notify_all();
    exec.wake();
}

/// Moves bytes until the program was collected and both ports ended. An error
/// means the exec is to be torn down: the transport is gone.
fn pump(exec: &Exec, stream_id: u32, sink: &FrameSink, mut pipes: Pipes) -> io::Result<()> {
    const PORTS: [u8; 2] = [EXEC_PORT_STDOUT, EXEC_PORT_STDERR];
    let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
    // Bytes of `pending`'s first chunk already written.
    let mut written = 0;
    // Stdin bytes dealt with whose credit is still to go back.
    let mut taken = 0;
    // Since when the ended program's ports have said nothing.
    let mut quiet: Option<Instant> = None;
    let mut buf = vec![0u8; MAX_DATA_CHUNK];
    loop {
        let (credit, stdin_eof, exit) = {
            let mut inbox = lock(&exec.inbox);
            if inbox.abort {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            pending.extend(inbox.stdin.drain(..));
            (inbox.credit, inbox.stdin_eof, inbox.exit)
        };
        if exit.is_some() {
            pipes.stdin = None;
            quiet.get_or_insert_with(Instant::now);
        }
        if pipes.stdin.is_none() {
            // Nobody reads it: the bytes are dropped and their credit returns.
            taken += pending.drain(..).map(|chunk| chunk.len()).sum::<usize>() - written;
            written = 0;
        } else if pending.is_empty() && stdin_eof {
            pipes.stdin = None;
        }
        if taken > 0 {
            {
                let mut inbox = lock(&exec.inbox);
                inbox.held = inbox.held.saturating_sub(taken);
            }
            sink.send(stream_id, &Message::ExecCredit { port: EXEC_PORT_STDIN, bytes: taken as u32 })?;
            taken = 0;
        }
        if exit.is_some() && pipes.outputs.iter().all(Option::is_none) {
            return Ok(());
        }

        let mut wanted = [(pipes.woken.as_raw_fd(), sys::POLLIN), (-1, 0), (-1, 0), (-1, 0)];
        if let (Some(stdin), false) = (&pipes.stdin, pending.is_empty()) {
            wanted[1] = (stdin.as_raw_fd(), sys::POLLOUT);
        }
        for (index, output) in pipes.outputs.iter().enumerate() {
            if let (Some(output), true) = (output, credit[index] > 0) {
                wanted[2 + index] = (output.as_raw_fd(), sys::POLLIN);
            }
        }
        let draining = wanted[2].0 >= 0 || wanted[3].0 >= 0;
        let patience = quiet.filter(|_| draining).map(|since| OUTPUT_DRAIN_GRACE.saturating_sub(since.elapsed()));
        let ready = sys::poll_ready(wanted, patience)?;

        if ready[0] {
            while matches!(pipes.woken.read(&mut buf), Ok(n) if n > 0) {}
        }
        if ready[1] {
            if let (Some(stdin), Some(chunk)) = (&mut pipes.stdin, pending.front()) {
                match stdin.write(&chunk[written..]) {
                    Ok(n) => {
                        written += n;
                        taken += n;
                        if written == chunk.len() {
                            pending.pop_front();
                            written = 0;
                        }
                    }
                    Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                    Err(_) => pipes.stdin = None,
                }
            }
        }
        for index in 0..2 {
            if !ready[2 + index] {
                continue;
            }
            let Some(output) = &mut pipes.outputs[index] else { continue };
            let room = credit[index].min(MAX_DATA_CHUNK as u64) as usize;
            match output.read(&mut buf[..room]) {
                Ok(0) => {}
                Ok(n) => {
                    lock(&exec.inbox).credit[index] -= n as u64;
                    sink.send(stream_id, &Message::ExecOut { port: PORTS[index], data: buf[..n].to_vec() })?;
                    quiet = quiet.map(|_| Instant::now());
                    continue;
                }
                Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
                Err(_) => {}
            }
            pipes.outputs[index] = None;
            sink.send(stream_id, &Message::ExecEof { port: PORTS[index] })?;
        }
        if !ready[2] && !ready[3] && quiet.is_some_and(|since| since.elapsed() >= OUTPUT_DRAIN_GRACE) {
            for index in 0..2 {
                if wanted[2 + index].0 >= 0 && pipes.outputs[index].take().is_some() {
                    sink.send(stream_id, &Message::ExecEof { port: PORTS[index] })?;
                }
            }
        }
    }
}

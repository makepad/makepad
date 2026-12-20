//! The host's side of non-PTY execs (`exec_pipes_v1`): the [`HostSession`]
//! methods that drive them and the [`ExecEvent`]s they report.
//!
//! Every method is non-blocking, like the rest of the session. Events come
//! through [`HostSession::try_exec_event`], a queue of their own, so a UI
//! that is slow to take them never holds up the transport's reader. It stays
//! bounded by credit: the guest may send only what was granted
//! ([`ExecRequest`], [`HostSession::send_exec_credit`]), so grant more as
//! output is used up. A port without credit is paused, and neither its end
//! nor [`ExecEvent::Exit`] arrives while it is. To stop reading for good,
//! [`HostSession::discard_exec`].
//!
//! Nothing is retried on its own: once the transport ends, every exec still
//! running reports [`ExecEvent::Unknown`].

use crate::supervisor::{HostSession, SendError, Shared};
use makepad_agent_vm_proto::{
    check_exec_open, Message, EXEC_PORT_STDERR, EXEC_PORT_STDIN, EXEC_PORT_STDOUT, EXEC_STDIN_WINDOW,
    MAX_DATA_CHUNK, STREAM_EXEC_BASE,
};
use std::collections::{HashMap, VecDeque};

/// Execs one guest may have running; further opens report `Full`.
pub const MAX_EXEC_STREAMS: usize = 256;
/// The credit a discarded exec keeps, returned half of it at a time.
const DISCARD_CREDIT: u32 = 64 * 1024;

/// One of an exec's output ports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecPort {
    Stdout,
    Stderr,
}

impl ExecPort {
    const ALL: [ExecPort; 2] = [ExecPort::Stdout, ExecPort::Stderr];

    fn wire(self) -> u8 {
        match self {
            ExecPort::Stdout => EXEC_PORT_STDOUT,
            ExecPort::Stderr => EXEC_PORT_STDERR,
        }
    }

    fn from_wire(port: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.wire() == port)
    }
}

/// A program to run on pipes. `argv` is taken literally: no shell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    /// A guest path ([`crate::path_map`]); empty for `/workspace`.
    pub cwd: String,
    pub env: Vec<(String, String)>,
    /// Without it the program's standard input is empty.
    pub stdin_open: bool,
    pub stdout_credit: u32,
    pub stderr_credit: u32,
}

/// What the guest reported about an exec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecEvent {
    Started { stream_id: u32 },
    /// The program did not start; nothing follows.
    Refused { stream_id: u32, reason: String },
    Output { stream_id: u32, port: ExecPort, data: Vec<u8> },
    Eof { stream_id: u32, port: ExecPort },
    /// The program ended and all its output arrived; the last event.
    Exit { stream_id: u32, code: i32, signal: i32 },
    /// Unknown (VM disconnected): the transport ended first, so how the
    /// program ended, if it did, will never be known. The last event.
    Unknown { stream_id: u32 },
}

struct ExecState {
    /// Output bytes the guest may still send, by port.
    credit: [u64; 2],
    eof: [bool; 2],
    /// Stdin bytes that may still be sent.
    window: usize,
    stdin_open: bool,
    started: bool,
    discarded: bool,
    /// Discarded bytes whose credit is still to go back.
    owed: [u32; 2],
}

/// The execs of a session and the events not yet taken.
#[derive(Default)]
pub(crate) struct ExecTable {
    open: HashMap<u32, ExecState>,
    events: VecDeque<ExecEvent>,
    next_id: u32,
    closed: bool,
}

impl ExecTable {
    /// The session ended: every exec still running is `Unknown`. Whether one
    /// was.
    pub(crate) fn close(&mut self) -> bool {
        self.closed = true;
        let mut lost: Vec<u32> = self.open.drain().map(|(stream_id, _)| stream_id).collect();
        lost.sort_unstable();
        self.events.extend(lost.iter().map(|&stream_id| ExecEvent::Unknown { stream_id }));
        !lost.is_empty()
    }

    fn free_id(&mut self) -> u32 {
        loop {
            let id = self.next_id.clamp(STREAM_EXEC_BASE, u32::MAX - 1);
            self.next_id = if id == u32::MAX - 1 { STREAM_EXEC_BASE } else { id + 1 };
            if !self.open.contains_key(&id) {
                return id;
            }
        }
    }

    /// Adds output to the queue, joined to the last event where it continues
    /// it, so a flood of tiny frames costs their bytes and no more.
    fn output(&mut self, stream_id: u32, port: ExecPort, data: Vec<u8>) {
        if let Some(ExecEvent::Output { stream_id: last, port: last_port, data: queued }) = self.events.back_mut() {
            if (*last, *last_port) == (stream_id, port) && queued.len() + data.len() <= MAX_DATA_CHUNK {
                queued.extend_from_slice(&data);
                return;
            }
        }
        self.events.push_back(ExecEvent::Output { stream_id, port, data });
    }
}

/// What one guest frame asks of the reader thread.
#[derive(Default)]
struct Outcome {
    wake: bool,
    grant: Option<Message>,
    /// The guest broke the protocol: the session ends.
    violation: bool,
}

impl ExecTable {
    fn on_frame(&mut self, stream_id: u32, message: Message) -> Outcome {
        let mut out = Outcome::default();
        let Some(state) = self.open.get_mut(&stream_id) else { return out };
        match message {
            Message::ExecAck { ok: true, .. } if !state.started => {
                state.started = true;
                self.events.push_back(ExecEvent::Started { stream_id });
                out.wake = true;
            }
            Message::ExecAck { ok: false, reason } if !state.started => {
                self.open.remove(&stream_id);
                self.events.push_back(ExecEvent::Refused { stream_id, reason });
                out.wake = true;
            }
            Message::ExecOut { port, data } => {
                let Some(port) = ExecPort::from_wire(port) else { return out };
                let index = port as usize;
                if state.eof[index] || data.len() as u64 > state.credit[index] {
                    out.violation = true;
                    return out;
                }
                state.credit[index] -= data.len() as u64;
                if state.discarded {
                    state.owed[index] += data.len() as u32;
                    if state.owed[index] >= DISCARD_CREDIT / 2 {
                        let bytes = std::mem::take(&mut state.owed[index]);
                        state.credit[index] += u64::from(bytes);
                        out.grant = Some(Message::ExecCredit { port: port.wire(), bytes });
                    }
                } else if !data.is_empty() {
                    self.output(stream_id, port, data);
                    out.wake = true;
                }
            }
            Message::ExecEof { port } => {
                let Some(port) = ExecPort::from_wire(port) else { return out };
                if !std::mem::replace(&mut state.eof[port as usize], true) {
                    self.events.push_back(ExecEvent::Eof { stream_id, port });
                    out.wake = true;
                }
            }
            Message::ExecCredit { port: EXEC_PORT_STDIN, bytes } => {
                state.window = state.window.saturating_add(bytes as usize).min(EXEC_STDIN_WINDOW as usize);
                out.wake = true;
            }
            Message::ExecExit { code, signal } => {
                self.open.remove(&stream_id);
                self.events.push_back(ExecEvent::Exit { stream_id, code, signal });
                out.wake = true;
            }
            _ => {}
        }
        out
    }
}

/// The reader thread's handling of the guest's exec frames.
pub(crate) fn on_guest_frame(shared: &Shared, stream_id: u32, message: Message) {
    let outcome = shared.execs().on_frame(stream_id, message);
    if outcome.violation {
        return shared.shutdown();
    }
    if let Some(grant) = outcome.grant {
        shared.answer(stream_id, &grant, None);
    }
    if outcome.wake {
        shared.wake();
    }
}

impl HostSession {
    /// Asks the guest to run `request` and returns the stream it will report
    /// on: [`ExecEvent::Started`] or [`ExecEvent::Refused`] comes first.
    /// Gated. `TooLarge` above the protocol's `MAX_EXEC_*` limits.
    pub fn open_exec(&self, request: &ExecRequest) -> Result<u32, SendError> {
        let ExecRequest { argv, cwd, env, stdin_open, stdout_credit, stderr_credit } = request;
        check_exec_open(argv, cwd, env).map_err(|_| SendError::TooLarge)?;
        let mut execs = self.shared().execs();
        if execs.closed {
            return Err(SendError::Closed);
        }
        if execs.open.len() >= MAX_EXEC_STREAMS {
            return Err(SendError::Full);
        }
        let stream_id = execs.free_id();
        let message = Message::ExecOpen {
            argv: argv.clone(),
            cwd: cwd.clone(),
            env: env.clone(),
            stdin_open: *stdin_open,
            stdout_credit: *stdout_credit,
            stderr_credit: *stderr_credit,
        };
        // Queued under the table's lock, so the answer finds the entry.
        self.send_gated(vec![Shared::frame(stream_id, &message)?])?;
        let state = ExecState {
            credit: [u64::from(*stdout_credit), u64::from(*stderr_credit)],
            eof: [false; 2],
            window: EXEC_STDIN_WINDOW as usize,
            stdin_open: *stdin_open,
            started: false,
            discarded: false,
            owed: [0; 2],
        };
        execs.open.insert(stream_id, state);
        Ok(stream_id)
    }

    /// Sends the front of `data` to the program's standard input and returns
    /// how many bytes went: as many as the stdin window holds. Keep the rest
    /// for after the next wake-up; `Full` when nothing fits. `Closed` once
    /// the program or its input ended. Gated.
    pub fn send_exec_stdin(&self, stream_id: u32, data: &[u8]) -> Result<usize, SendError> {
        let mut execs = self.shared().execs();
        let state = execs.open.get_mut(&stream_id).filter(|s| s.stdin_open).ok_or(SendError::Closed)?;
        let fits = data.len().min(state.window);
        if fits == 0 {
            return if data.is_empty() { Ok(0) } else { Err(SendError::Full) };
        }
        let frames = data[..fits]
            .chunks(MAX_DATA_CHUNK)
            .map(|chunk| Shared::frame(stream_id, &Message::ExecStdin { data: chunk.to_vec() }))
            .collect::<Result<_, _>>()?;
        self.send_gated(frames)?;
        state.window -= fits;
        Ok(fits)
    }

    /// Ends the program's standard input after what was sent. Gated.
    pub fn send_exec_stdin_eof(&self, stream_id: u32) -> Result<(), SendError> {
        let mut execs = self.shared().execs();
        let Some(state) = execs.open.get_mut(&stream_id).filter(|s| s.stdin_open) else { return Ok(()) };
        self.send_gated(vec![Shared::frame(stream_id, &Message::ExecStdinEof)?])?;
        state.stdin_open = false;
        Ok(())
    }

    /// Lets the guest send `bytes` more on `port`. Nothing to do once the
    /// exec ended.
    pub fn send_exec_credit(&self, stream_id: u32, port: ExecPort, bytes: u32) -> Result<(), SendError> {
        let mut execs = self.shared().execs();
        if execs.closed {
            return Err(SendError::Closed);
        }
        let Some(state) = execs.open.get_mut(&stream_id) else { return Ok(()) };
        self.send_control(stream_id, &Message::ExecCredit { port: port.wire(), bytes })?;
        state.credit[port as usize] = state.credit[port as usize].saturating_add(u64::from(bytes));
        Ok(())
    }

    /// Sends `signum` (1 to 64, else `TooLarge`) to the program's process
    /// group. Nothing to do once the exec ended.
    pub fn signal_exec(&self, stream_id: u32, signum: i32) -> Result<(), SendError> {
        if !(1..=64).contains(&signum) {
            return Err(SendError::TooLarge);
        }
        let execs = self.shared().execs();
        if execs.closed {
            return Err(SendError::Closed);
        }
        if !execs.open.contains_key(&stream_id) {
            return Ok(());
        }
        self.send_control(stream_id, &Message::ExecSignal { signum })
    }

    /// No more output is wanted: what is queued is dropped, what still comes
    /// is drained unseen, so the program can finish. Its `Eof`s and `Exit`
    /// are still reported. Does not signal it ([`signal_exec`](Self::signal_exec)).
    pub fn discard_exec(&self, stream_id: u32) -> Result<(), SendError> {
        let mut execs = self.shared().execs();
        if let Some(state) = execs.open.get_mut(&stream_id).filter(|s| !s.discarded) {
            for port in ExecPort::ALL {
                let grant = Message::ExecCredit { port: port.wire(), bytes: DISCARD_CREDIT };
                self.send_control(stream_id, &grant)?;
                state.credit[port as usize] = state.credit[port as usize].saturating_add(u64::from(DISCARD_CREDIT));
            }
            state.discarded = true;
        }
        execs.events.retain(|event| !matches!(event, ExecEvent::Output { stream_id: id, .. } if *id == stream_id));
        Ok(())
    }

    /// The next exec event, without waiting.
    pub fn try_exec_event(&self) -> Option<ExecEvent> {
        self.shared().execs().events.pop_front()
    }

    /// Execs open or opening right now.
    pub fn exec_count(&self) -> usize {
        self.shared().execs().open.len()
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

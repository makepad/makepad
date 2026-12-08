//! Agents in a PTY: start one, stream what it prints, feed what is typed,
//! resize it, signal it, report how it ended.

use crate::mux::FrameSink;
use crate::sys;
use makepad_agent_vm_proto::Message;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::Duration;

/// What to start, with its whole environment already decided.
#[derive(Clone, Debug)]
pub struct SpawnSpec {
    pub bin: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
}

/// How long the exit report waits for the last output after the agent ended.
/// A grandchild that keeps the terminal open would otherwise hold the report
/// back forever; its later output still arrives, after the `ExitStatus`.
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(500);

/// A running agent.
pub struct AgentSession {
    pid: i32,
    master: File,
    input: Sender<Vec<u8>>,
    exited: Arc<AtomicBool>,
}

impl AgentSession {
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// Queues bytes for the agent's terminal input. Never waits: a writer
    /// thread feeds the PTY, so an agent that does not read cannot stall the
    /// transport.
    pub fn write(&self, data: Vec<u8>) {
        let _ = self.input.send(data);
    }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        sys::set_window_size(&self.master, cols, rows)
    }

    /// Signals the agent's process group. A no-op once the agent was
    /// collected: its pid may belong to another process by then.
    pub fn signal(&self, signum: i32) -> io::Result<()> {
        if self.exited.load(Ordering::SeqCst) {
            return Ok(());
        }
        sys::signal_group(self.pid, signum)
    }
}

/// Starts `spec` in a new PTY as a session leader. Its output goes to `sink`
/// as `PtyOut` on `stream_id`, followed by one `ExitStatus`; `on_exit` runs
/// after that report.
pub fn spawn_agent(
    stream_id: u32,
    spec: &SpawnSpec,
    sink: FrameSink,
    on_exit: impl FnOnce(i32) + Send + 'static,
) -> io::Result<AgentSession> {
    if spec.bin.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no program named"));
    }
    let (master, slave) = sys::open_pty(spec.cols, spec.rows)?;
    let mut command = Command::new(&spec.bin);
    command
        .args(&spec.args)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(&spec.cwd)
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    sys::make_session_leader(&mut command);
    let mut child = command.spawn()?;
    // The command still holds the slave: while this process keeps it open the
    // master never reads end-of-file.
    drop(command);
    let pid = child.id() as i32;

    let exited = Arc::new(AtomicBool::new(false));
    let (input, input_rx) = channel::<Vec<u8>>();
    let (drained_tx, drained_rx) = channel::<()>();

    let mut reader = master.try_clone()?;
    let reader_sink = sink.clone();
    std::thread::Builder::new().name("agent-pty-out".to_string()).spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match reader.read(&mut buf) {
                // Linux reports the closed slave as EIO, macOS as end-of-file.
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let wrap = |data: Vec<u8>| Message::PtyOut { data };
                    if reader_sink.send_data(stream_id, &buf[..n], wrap).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = drained_tx.send(());
    })?;

    let mut writer = master.try_clone()?;
    std::thread::Builder::new().name("agent-pty-in".to_string()).spawn(move || {
        for data in input_rx {
            if writer.write_all(&data).is_err() {
                break;
            }
        }
    })?;

    let waiter_exited = exited.clone();
    std::thread::Builder::new().name("agent-wait".to_string()).spawn(move || {
        let (code, signal) = match child.wait() {
            Ok(status) => match status.signal() {
                Some(signal) => (128 + signal, signal),
                None => (status.code().unwrap_or(-1), 0),
            },
            Err(_) => (-1, 0),
        };
        waiter_exited.store(true, Ordering::SeqCst);
        let _ = drained_rx.recv_timeout(OUTPUT_DRAIN_GRACE);
        let _ = sink.send(stream_id, &Message::ExitStatus { code, signal });
        on_exit(pid);
    })?;

    Ok(AgentSession { pid, master, input, exited })
}

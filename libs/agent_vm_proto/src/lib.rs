//! The agent micro-VM wire protocol.
//!
//! One ordered byte stream (virtio-vsock in a VM, a loopback socket in host
//! tests) carries frames. Every frame is a 16-byte header and a payload:
//!
//! ```text
//! magic "MAVM" (4) | version u16 | msg_type u16 | stream_id u32 | payload_len u32 | payload
//! ```
//!
//! All integers are little-endian. `stream_id` multiplexes independent
//! conversations over the one transport: [`STREAM_CONTROL`] for pings and the
//! session's resume handshake, one id per agent PTY, one id per proxied
//! connection, one id per accelerated tool run, one id per non-PTY exec
//! (`exec_pipes_v1`).
//!
//! Both ends treat the other as untrusted input: a frame with a wrong magic,
//! an unknown version, a payload above [`MAX_PAYLOAD`] or a malformed body is
//! an error, never a panic and never an unbounded allocation.

#![forbid(unsafe_code)]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod clipboard;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// Only the immutable lower layer crosses the host boundary. PID 1
/// supplies a private upper for generated files such as Cargo.lock.
pub const BUILD_LOWER: &str = "/run/devhub/base";
pub const BUILD_ROOT: &str = "/src";
/// Temporary files stay on the guest's private disk, which PID 1 prepares: through the lease
/// share each would cost the host's store a commit. Only the guest names it to its commands:
/// an image whose PID 1 does not make the folder keeps the one it has.
pub const BUILD_TMP: &str = "/target/tmp";
pub const BUILD_TMP_VARS: [&str; 3] = ["TMPDIR", "TMP", "TEMP"];

/// The host publishes only verified archives. The PTY child expands them
/// into private Linux storage, with a separate copy for a mutable app home.
pub const BUILD_ARCHIVES: &str = "archives";
pub const BUILD_INPUTS: &str = "/tmp/devhub/inputs";
pub const BUILD_HOMES: &str = "/tmp/devhub/homes";

pub fn is_input_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn build_input(path: &str) -> Option<&str> {
    let (parent, hash) = path.rsplit_once('/')?;
    (matches!(parent, BUILD_INPUTS | BUILD_HOMES) && is_input_hash(hash)).then_some(hash)
}

/// Ordered MountWorkspace requests after a MakepadOS build guest resumes.
pub const BUILD_MOUNTS: &[(&str, &str, bool)] = &[("workspace", BUILD_LOWER, true), ("lease", "/lease", false)];

/// The guest and the host both start with these paths. No host paths for
/// scratch, toolchains or output are valid inside a Linux build VM.
pub const BUILD_ENV: &[(&str, &str)] = &[
    ("RELAX_WORKSPACE", BUILD_ROOT), ("CARGO_TARGET_DIR", "/target/build"), ("CARGO_HOME", "/target/cargo-home"),
    ("CARGO_NET_OFFLINE", "true"), ("HOME", "/tmp"), ("PATH", "/lease/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:/target/cargo-home/bin"),
    ("DEVHUB_KEEP", "/lease/keep"), ("DEVHUB_YIELD", "/lease/yield"),
    ("DEVHUB_TOLD", "/lease/told"), ("MAKEPAD_TEST_ARTIFACTS", "/lease/artifacts"),
];

/// The four bytes every frame starts with.
pub const MAGIC: [u8; 4] = *b"MAVM";
/// The protocol version this crate speaks.
pub const VERSION: u16 = 1;
/// Bytes in a frame header.
pub const HEADER_LEN: usize = 16;
/// The largest payload a frame may carry (16 MiB).
pub const MAX_PAYLOAD: usize = 16 << 20;
/// Most arguments one `AccelOpen` may carry (the accel engine's ingress cap).
pub const MAX_ACCEL_ARGS: usize = 4_096;
/// Most targets one `AccelOpen` may carry.
pub const MAX_ACCEL_TARGETS: usize = 4_096;
/// Most bytes of argument and target display text one `AccelOpen` may carry,
/// together.
pub const MAX_ACCEL_ARG_BYTES: usize = 256 * 1024;

/// Most arguments (`argv[0]` included) one `ExecOpen` may carry.
pub const MAX_EXEC_ARGS: usize = 65_536;
/// Most environment variables one `ExecOpen` may carry.
pub const MAX_EXEC_ENV: usize = 4_096;
/// Most bytes of `argv`, `cwd`, and environment keys and values one
/// `ExecOpen` may carry, together (Linux's usual `ARG_MAX`).
pub const MAX_EXEC_ARG_BYTES: usize = 2 << 20;
/// Most bytes of an `ExecAck`'s reason.
pub const MAX_EXEC_REASON: usize = 4 * 1024;
/// The stdin bytes a host may have outstanding on one exec: it starts with
/// this much and the guest returns it (`ExecCredit` on [`EXEC_PORT_STDIN`])
/// as the program takes the bytes.
pub const EXEC_STDIN_WINDOW: u32 = 256 * 1024;

/// The exec ports. Stdin is named only by `ExecCredit`; `ExecOut` and
/// `ExecEof` carry stdout or stderr.
pub const EXEC_PORT_STDIN: u8 = 0;
pub const EXEC_PORT_STDOUT: u8 = 1;
pub const EXEC_PORT_STDERR: u8 = 2;

/// The stream pings and pongs travel on.
pub const STREAM_CONTROL: u32 = 0;
/// The stream of the first agent PTY, by convention.
pub const STREAM_PTY: u32 = 1;
/// The stream guest surfaces arrive on.
pub const STREAM_SURFACE: u32 = 2;
/// Proxied connections take ids from here upward, below [`STREAM_ACCEL_BASE`].
pub const STREAM_PROXY_BASE: u32 = 0x100;
/// Accelerated tool runs (`softvm.accel`) take ids from here upward.
pub const STREAM_ACCEL_BASE: u32 = 0x1000_0000;
/// Non-PTY execs take ids from here upward.
pub const STREAM_EXEC_BASE: u32 = 0x2000_0000;

/// The vsock port the guest init connects to on the host.
pub const VSOCK_PORT: u32 = 5000;
/// The vsock context id of the host.
pub const VSOCK_CID_HOST: u32 = 2;

/// `Signal::signum` values the host sends.
pub const SIGINT: i32 = 2;
pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;

/// `SurfaceFrame::format`: 4 bytes per pixel, B G R X in memory.
pub const SURFACE_FORMAT_XRGB8888: u32 = 0;
/// `SurfaceFrame::format`: 4 bytes per pixel, R G B A in memory.
pub const SURFACE_FORMAT_RGBA8888: u32 = 1;

/// The widest and tallest surface a `SurfaceFrame` may describe.
pub const MAX_SURFACE_DIM: u32 = 16384;

/// Checks that a `SurfaceFrame`'s numbers describe the pixels it carries: a
/// known format, a size within [`MAX_SURFACE_DIM`], a stride that holds a
/// row, and enough bytes for every row. The receiver runs it before it
/// indexes into `pixels`.
pub fn check_surface(
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
    pixels_len: usize,
) -> Result<(), &'static str> {
    if format != SURFACE_FORMAT_XRGB8888 && format != SURFACE_FORMAT_RGBA8888 {
        return Err("unknown surface format");
    }
    if width == 0 || height == 0 || width > MAX_SURFACE_DIM || height > MAX_SURFACE_DIM {
        return Err("surface size out of range");
    }
    if u64::from(stride) < u64::from(width) * 4 {
        return Err("surface stride is shorter than a row");
    }
    // The last row needs only its pixels, not a whole stride.
    let needed = u64::from(stride) * u64::from(height - 1) + u64::from(width) * 4;
    if (pixels_len as u64) < needed {
        return Err("surface pixels are shorter than its size");
    }
    Ok(())
}

mod msg_type {
    pub const CONTROL_PING: u16 = 1;
    pub const CONTROL_PONG: u16 = 2;
    pub const SPAWN_AGENT: u16 = 3;
    pub const PTY_IN: u16 = 4;
    pub const PTY_OUT: u16 = 5;
    pub const RESIZE: u16 = 6;
    pub const SIGNAL: u16 = 7;
    pub const EXIT_STATUS: u16 = 8;
    pub const PROXY_CONNECT: u16 = 9;
    pub const PROXY_CONNECT_ACK: u16 = 10;
    pub const PROXY_DATA: u16 = 11;
    pub const PROXY_CLOSE: u16 = 12;
    pub const SURFACE_FRAME: u16 = 13;
    pub const TEMPLATE_READY: u16 = 14;
    pub const RESUME_SEED: u16 = 15;
    pub const RESUME_ACK: u16 = 16;
    pub const CLOCK_SYNC: u16 = 17;
    pub const MOUNT_WORKSPACE: u16 = 18;
    pub const MOUNT_ACK: u16 = 19;
    pub const ACCEL_OPEN: u16 = 20;
    pub const ACCEL_CREDIT: u16 = 21;
    pub const ACCEL_CANCEL: u16 = 22;
    pub const ACCEL_EVENT: u16 = 23;
    pub const EXEC_OPEN: u16 = 24;
    pub const EXEC_ACK: u16 = 25;
    pub const EXEC_STDIN: u16 = 26;
    pub const EXEC_STDIN_EOF: u16 = 27;
    pub const EXEC_OUT: u16 = 28;
    pub const EXEC_CREDIT: u16 = 29;
    pub const EXEC_EOF: u16 = 30;
    pub const EXEC_SIGNAL: u16 = 31;
    pub const EXEC_EXIT: u16 = 32;
    pub const PROBE_GPU: u16 = 33;
    pub const GPU_ACK: u16 = 34;
    pub const PROBE_PCI_GPU: u16 = 35;
}

/// `AccelEventKind` subtags on the wire.
mod accel_subtag {
    pub const STDOUT: u8 = 0;
    pub const STDERR: u8 = 1;
    pub const DONE: u8 = 2;
    pub const FALLBACK: u8 = 3;
}

/// A path operand of an accelerated tool run: the inode the guest shim's
/// `stat` (or `lstat` for `find`) gave, and the operand as typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccelTarget {
    pub ino: u64,
    pub display: String,
}

/// A guest shim's request to run a tool through `softvm.accel`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccelOpen {
    /// 1 `rg`, 2 `grep`, 3 `find`.
    pub tool: u8,
    /// The working directory's inode, 0 when it is off the workspace.
    pub cwd_ino: u64,
    /// `argv[1..]`.
    pub args: Vec<String>,
    pub targets: Vec<AccelTarget>,
    pub stdin_is_tty: bool,
    pub stdout_is_tty: bool,
    pub stdin_is_pipe_or_file: bool,
    pub locale: String,
    pub has_external_ignore_cfg: bool,
    pub initial_credit: u32,
}

/// What the host reports on an accelerated tool run's stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccelEventKind {
    /// Bytes for the tool's standard output; they use up credit.
    Stdout(Vec<u8>),
    /// Bytes for the tool's standard error.
    Stderr(Vec<u8>),
    /// The run ended with this exit code.
    Done(i32),
    /// The host cannot reproduce this run exactly: the shim runs the real
    /// tool. Only ever sent before the first output byte.
    Fallback,
}

/// Checks an `ExecOpen`'s program line against the `MAX_EXEC_*` limits. A
/// sender runs it first: a peer refuses a frame above them and the whole
/// transport ends with it.
pub fn check_exec_open(argv: &[String], cwd: &str, env: &[(String, String)]) -> Result<(), ProtoError> {
    if argv.len() > MAX_EXEC_ARGS {
        return Err(ProtoError::LimitExceeded("exec arguments"));
    }
    if env.len() > MAX_EXEC_ENV {
        return Err(ProtoError::LimitExceeded("exec environment"));
    }
    let args: usize = argv.iter().map(String::len).sum();
    let vars: usize = env.iter().map(|(key, value)| key.len() + value.len()).sum();
    if args + cwd.len() + vars > MAX_EXEC_ARG_BYTES {
        return Err(ProtoError::LimitExceeded("exec argument bytes"));
    }
    Ok(())
}

/// What a frame says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    ControlPing { seq: u64 },
    ControlPong { seq: u64, uptime_ms: u64 },
    /// Host to guest: start `bin` in a new PTY; its output comes back on the
    /// frame's stream.
    SpawnAgent {
        bin: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cwd: String,
        cols: u16,
        rows: u16,
    },
    /// Host to guest: bytes typed into the PTY.
    PtyIn { data: Vec<u8> },
    /// Guest to host: bytes the PTY produced.
    PtyOut { data: Vec<u8> },
    Resize { cols: u16, rows: u16 },
    /// Host to guest: deliver a signal to the agent's process group.
    Signal { signum: i32 },
    /// Guest to host: the agent ended. `signal` is 0 for a normal exit.
    ExitStatus { code: i32, signal: i32 },
    /// Guest to host: open an outbound connection through the egress proxy.
    ProxyConnect { host: String, port: u16 },
    /// Host to guest: the proxy's answer to a `ProxyConnect`.
    ProxyConnectAck { ok: bool, reason: String },
    /// Either way: bytes of a proxied connection.
    ProxyData { data: Vec<u8> },
    /// Either way: the proxied connection is over.
    ProxyClose,
    /// Guest to host: one picture of a guest surface.
    SurfaceFrame {
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        pixels: Vec<u8>,
    },
    /// Guest to host: PID 1 is idle before any workspace mount, with its
    /// queues drained; the host may take a template snapshot now.
    TemplateReady,
    /// Host to guest, frame #1 of a cloned session: fresh entropy for the
    /// guest kernel's CSPRNG and the host's wall clock.
    ResumeSeed { entropy: [u8; 64], epoch_ns: u64, generation: u64 },
    /// Guest to host: what applying the `ResumeSeed` of `generation` did.
    ResumeAck { generation: u64, clock_ok: bool, rng_ok: bool },
    /// Host to guest: the wall clock, to be moved forward only.
    ClockSync { epoch_ns: u64 },
    /// Discover the virtio GPU attached to a seeded build clone before its mounts.
    ProbeGpu,
    /// Check the assigned PCI display controller in a seeded build guest before its mounts.
    ProbePciGpu { vendor: u16, device: u16 },
    /// Guest to host: whether the requested GPU has a usable DRM render node.
    GpuAck { ok: bool, reason: String },
    /// Host to guest: mount the virtio-fs `tag` at `target`.
    MountWorkspace { tag: String, target: String, read_only: bool },
    /// Guest to host: the answer to a `MountWorkspace`.
    MountAck { ok: bool, reason: String },
    /// Guest to host: run a read-only search tool through `softvm.accel`.
    AccelOpen(AccelOpen),
    /// Guest to host: the shim wrote this many more stdout bytes.
    AccelCredit { bytes: u32 },
    /// Guest to host: the tool's reader is gone; stop the run.
    AccelCancel,
    /// Host to guest: output, the exit code, or a fallback.
    AccelEvent(AccelEventKind),
    /// Host to guest: run `argv[0]` with `argv[1..]`, no shell and no
    /// terminal, on the frame's stream. The credits are the stdout and stderr
    /// bytes the guest may send before it needs more.
    ExecOpen {
        argv: Vec<String>,
        cwd: String,
        env: Vec<(String, String)>,
        stdin_open: bool,
        stdout_credit: u32,
        stderr_credit: u32,
    },
    /// Guest to host: whether the program started. Nothing follows a refusal.
    ExecAck { ok: bool, reason: String },
    /// Host to guest: bytes for the program's standard input.
    ExecStdin { data: Vec<u8> },
    /// Host to guest: standard input ends after what was sent.
    ExecStdinEof,
    /// Guest to host: output of `port` (stdout or stderr).
    ExecOut { port: u8, data: Vec<u8> },
    /// More bytes may be sent on `port`: stdout and stderr credit goes to the
    /// guest, stdin credit to the host.
    ExecCredit { port: u8, bytes: u32 },
    /// Guest to host: `port` (stdout or stderr) ended.
    ExecEof { port: u8 },
    /// Host to guest: deliver a signal to the program's process group.
    ExecSignal { signum: i32 },
    /// Guest to host: the program ended and both its ports are done; the last
    /// frame of the exec. `signal` is 0 for a normal exit.
    ExecExit { code: i32, signal: i32 },
}

/// One decoded frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub stream_id: u32,
    pub message: Message,
}

/// Why a frame could not be encoded or decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtoError {
    /// The stream does not start a frame with `MAVM`.
    BadMagic([u8; 4]),
    /// The peer speaks another protocol version.
    BadVersion(u16),
    /// The payload length is above [`MAX_PAYLOAD`].
    Oversized(u64),
    /// A message type this version does not know.
    UnknownType(u16),
    /// The payload ended before the message did.
    Truncated,
    /// The payload goes on after the message ended.
    TrailingBytes(usize),
    /// A string field is not UTF-8.
    BadUtf8,
    /// A boolean field is neither 0 nor 1.
    BadBool(u8),
    /// A tagged field holds a tag this version does not know.
    BadSubtag(u8),
    /// A list, its text or a number is above its limit (`MAX_ACCEL_*`,
    /// `MAX_EXEC_*`, [`MAX_DATA_CHUNK`] for exec data, the signal range).
    LimitExceeded(&'static str),
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::BadMagic(m) => write!(f, "bad frame magic {m:02x?}"),
            ProtoError::BadVersion(v) => write!(f, "unsupported protocol version {v}"),
            ProtoError::Oversized(n) => {
                write!(f, "payload of {n} bytes is above the {MAX_PAYLOAD} byte limit")
            }
            ProtoError::UnknownType(t) => write!(f, "unknown message type {t}"),
            ProtoError::Truncated => write!(f, "payload ended inside a message"),
            ProtoError::TrailingBytes(n) => write!(f, "{n} bytes left after the message"),
            ProtoError::BadUtf8 => write!(f, "a string field is not UTF-8"),
            ProtoError::BadBool(b) => write!(f, "a boolean field holds {b}"),
            ProtoError::BadSubtag(t) => write!(f, "unknown subtag {t}"),
            ProtoError::LimitExceeded(what) => write!(f, "{what} above its limit"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ProtoError {}

// ---- payload writer ----

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}
/// A length-prefixed byte run. A run longer than `u32::MAX` cannot be framed;
/// its length saturates and the frame is refused as oversized by the caller.
fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, u32::try_from(bytes.len()).unwrap_or(u32::MAX));
    out.extend_from_slice(bytes);
}
fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

// ---- payload reader ----

struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtoError> {
        if self.buf.len() < n {
            return Err(ProtoError::Truncated);
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtoError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8, ProtoError> {
        Ok(self.array::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, ProtoError> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32, ProtoError> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64, ProtoError> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    fn i32(&mut self) -> Result<i32, ProtoError> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    fn bool(&mut self) -> Result<bool, ProtoError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(ProtoError::BadBool(other)),
        }
    }
    fn bytes(&mut self) -> Result<Vec<u8>, ProtoError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
    fn string(&mut self) -> Result<String, ProtoError> {
        String::from_utf8(self.bytes()?).map_err(|_| ProtoError::BadUtf8)
    }
    /// An element count. Every element takes at least `min_size` bytes, so a
    /// count the rest of the payload cannot hold is refused before anything
    /// is allocated for it.
    fn count(&mut self, min_size: usize) -> Result<usize, ProtoError> {
        let count = self.u32()? as usize;
        if count.saturating_mul(min_size) > self.buf.len() {
            return Err(ProtoError::Truncated);
        }
        Ok(count)
    }
    /// An element count also capped at `max`, checked before any allocation.
    fn count_at_most(&mut self, min_size: usize, max: usize, what: &'static str) -> Result<usize, ProtoError> {
        let count = self.count(min_size)?;
        if count > max {
            return Err(ProtoError::LimitExceeded(what));
        }
        Ok(count)
    }
    /// A string whose length comes out of `budget`, checked before it is
    /// copied.
    fn string_within(&mut self, budget: &mut usize, what: &'static str) -> Result<String, ProtoError> {
        let len = self.u32()? as usize;
        if len > *budget {
            return Err(ProtoError::LimitExceeded(what));
        }
        *budget -= len;
        let bytes = self.take(len)?;
        core::str::from_utf8(bytes).map(String::from).map_err(|_| ProtoError::BadUtf8)
    }
    /// Exec data: one chunk at most, refused before it is copied.
    fn chunk(&mut self) -> Result<Vec<u8>, ProtoError> {
        let len = self.u32()? as usize;
        if len > MAX_DATA_CHUNK {
            return Err(ProtoError::LimitExceeded("exec data chunk"));
        }
        Ok(self.take(len)?.to_vec())
    }
    /// An exec port from `first` to stderr.
    fn port(&mut self, first: u8) -> Result<u8, ProtoError> {
        let port = self.u8()?;
        if port < first || port > EXEC_PORT_STDERR {
            return Err(ProtoError::BadSubtag(port));
        }
        Ok(port)
    }
    fn finish(self) -> Result<(), ProtoError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(ProtoError::TrailingBytes(self.buf.len()))
        }
    }
}

impl Message {
    /// The wire number of this message.
    pub fn msg_type(&self) -> u16 {
        match self {
            Message::ControlPing { .. } => msg_type::CONTROL_PING,
            Message::ControlPong { .. } => msg_type::CONTROL_PONG,
            Message::SpawnAgent { .. } => msg_type::SPAWN_AGENT,
            Message::PtyIn { .. } => msg_type::PTY_IN,
            Message::PtyOut { .. } => msg_type::PTY_OUT,
            Message::Resize { .. } => msg_type::RESIZE,
            Message::Signal { .. } => msg_type::SIGNAL,
            Message::ExitStatus { .. } => msg_type::EXIT_STATUS,
            Message::ProxyConnect { .. } => msg_type::PROXY_CONNECT,
            Message::ProxyConnectAck { .. } => msg_type::PROXY_CONNECT_ACK,
            Message::ProxyData { .. } => msg_type::PROXY_DATA,
            Message::ProxyClose => msg_type::PROXY_CLOSE,
            Message::SurfaceFrame { .. } => msg_type::SURFACE_FRAME,
            Message::TemplateReady => msg_type::TEMPLATE_READY,
            Message::ResumeSeed { .. } => msg_type::RESUME_SEED,
            Message::ResumeAck { .. } => msg_type::RESUME_ACK,
            Message::ClockSync { .. } => msg_type::CLOCK_SYNC,
            Message::ProbeGpu => msg_type::PROBE_GPU,
            Message::ProbePciGpu { .. } => msg_type::PROBE_PCI_GPU,
            Message::GpuAck { .. } => msg_type::GPU_ACK,
            Message::MountWorkspace { .. } => msg_type::MOUNT_WORKSPACE,
            Message::MountAck { .. } => msg_type::MOUNT_ACK,
            Message::AccelOpen(_) => msg_type::ACCEL_OPEN,
            Message::AccelCredit { .. } => msg_type::ACCEL_CREDIT,
            Message::AccelCancel => msg_type::ACCEL_CANCEL,
            Message::AccelEvent(_) => msg_type::ACCEL_EVENT,
            Message::ExecOpen { .. } => msg_type::EXEC_OPEN,
            Message::ExecAck { .. } => msg_type::EXEC_ACK,
            Message::ExecStdin { .. } => msg_type::EXEC_STDIN,
            Message::ExecStdinEof => msg_type::EXEC_STDIN_EOF,
            Message::ExecOut { .. } => msg_type::EXEC_OUT,
            Message::ExecCredit { .. } => msg_type::EXEC_CREDIT,
            Message::ExecEof { .. } => msg_type::EXEC_EOF,
            Message::ExecSignal { .. } => msg_type::EXEC_SIGNAL,
            Message::ExecExit { .. } => msg_type::EXEC_EXIT,
        }
    }

    /// Appends the payload bytes of this message to `out`.
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        match self {
            Message::ControlPing { seq } => put_u64(out, *seq),
            Message::ControlPong { seq, uptime_ms } => {
                put_u64(out, *seq);
                put_u64(out, *uptime_ms);
            }
            Message::SpawnAgent { bin, args, env, cwd, cols, rows } => {
                put_str(out, bin);
                put_u32(out, u32::try_from(args.len()).unwrap_or(u32::MAX));
                for arg in args {
                    put_str(out, arg);
                }
                put_u32(out, u32::try_from(env.len()).unwrap_or(u32::MAX));
                for (key, value) in env {
                    put_str(out, key);
                    put_str(out, value);
                }
                put_str(out, cwd);
                put_u16(out, *cols);
                put_u16(out, *rows);
            }
            Message::PtyIn { data } | Message::PtyOut { data } | Message::ProxyData { data } => {
                put_bytes(out, data)
            }
            Message::Resize { cols, rows } => {
                put_u16(out, *cols);
                put_u16(out, *rows);
            }
            Message::Signal { signum } => put_i32(out, *signum),
            Message::ExitStatus { code, signal } => {
                put_i32(out, *code);
                put_i32(out, *signal);
            }
            Message::ProxyConnect { host, port } => {
                put_str(out, host);
                put_u16(out, *port);
            }
            Message::ProxyConnectAck { ok, reason } => {
                out.push(u8::from(*ok));
                put_str(out, reason);
            }
            Message::ProxyClose => {}
            Message::SurfaceFrame { width, height, stride, format, pixels } => {
                put_u32(out, *width);
                put_u32(out, *height);
                put_u32(out, *stride);
                put_u32(out, *format);
                put_bytes(out, pixels);
            }
            Message::TemplateReady | Message::ProbeGpu | Message::AccelCancel => {}
            Message::ProbePciGpu { vendor, device } => {
                put_u16(out, *vendor);
                put_u16(out, *device);
            }
            Message::ResumeSeed { entropy, epoch_ns, generation } => {
                out.extend_from_slice(entropy);
                put_u64(out, *epoch_ns);
                put_u64(out, *generation);
            }
            Message::ResumeAck { generation, clock_ok, rng_ok } => {
                put_u64(out, *generation);
                out.push(u8::from(*clock_ok));
                out.push(u8::from(*rng_ok));
            }
            Message::ClockSync { epoch_ns } => put_u64(out, *epoch_ns),
            Message::MountWorkspace { tag, target, read_only } => {
                put_str(out, tag);
                put_str(out, target);
                out.push(u8::from(*read_only));
            }
            Message::MountAck { ok, reason } | Message::GpuAck { ok, reason } => {
                out.push(u8::from(*ok));
                put_str(out, reason);
            }
            Message::AccelOpen(AccelOpen {
                tool,
                cwd_ino,
                args,
                targets,
                stdin_is_tty,
                stdout_is_tty,
                stdin_is_pipe_or_file,
                locale,
                has_external_ignore_cfg,
                initial_credit,
            }) => {
                out.push(*tool);
                put_u64(out, *cwd_ino);
                put_u32(out, u32::try_from(args.len()).unwrap_or(u32::MAX));
                for arg in args {
                    put_str(out, arg);
                }
                put_u32(out, u32::try_from(targets.len()).unwrap_or(u32::MAX));
                for target in targets {
                    put_u64(out, target.ino);
                    put_str(out, &target.display);
                }
                out.push(u8::from(*stdin_is_tty));
                out.push(u8::from(*stdout_is_tty));
                out.push(u8::from(*stdin_is_pipe_or_file));
                put_str(out, locale);
                out.push(u8::from(*has_external_ignore_cfg));
                put_u32(out, *initial_credit);
            }
            Message::AccelCredit { bytes } => put_u32(out, *bytes),
            Message::AccelEvent(kind) => match kind {
                AccelEventKind::Stdout(data) => {
                    out.push(accel_subtag::STDOUT);
                    put_bytes(out, data);
                }
                AccelEventKind::Stderr(data) => {
                    out.push(accel_subtag::STDERR);
                    put_bytes(out, data);
                }
                AccelEventKind::Done(code) => {
                    out.push(accel_subtag::DONE);
                    put_i32(out, *code);
                }
                AccelEventKind::Fallback => out.push(accel_subtag::FALLBACK),
            },
            Message::ExecOpen { argv, cwd, env, stdin_open, stdout_credit, stderr_credit } => {
                put_u32(out, u32::try_from(argv.len()).unwrap_or(u32::MAX));
                for arg in argv {
                    put_str(out, arg);
                }
                put_str(out, cwd);
                put_u32(out, u32::try_from(env.len()).unwrap_or(u32::MAX));
                for (key, value) in env {
                    put_str(out, key);
                    put_str(out, value);
                }
                out.push(u8::from(*stdin_open));
                put_u32(out, *stdout_credit);
                put_u32(out, *stderr_credit);
            }
            Message::ExecAck { ok, reason } => {
                out.push(u8::from(*ok));
                put_str(out, reason);
            }
            Message::ExecStdin { data } => put_bytes(out, data),
            Message::ExecStdinEof => {}
            Message::ExecOut { port, data } => {
                out.push(*port);
                put_bytes(out, data);
            }
            Message::ExecCredit { port, bytes } => {
                out.push(*port);
                put_u32(out, *bytes);
            }
            Message::ExecEof { port } => out.push(*port),
            Message::ExecSignal { signum } => put_i32(out, *signum),
            Message::ExecExit { code, signal } => {
                put_i32(out, *code);
                put_i32(out, *signal);
            }
        }
    }

    /// Decodes the payload of a frame of type `msg_type`. A payload above
    /// [`MAX_PAYLOAD`], and an `AccelOpen` or `ExecOpen` above its limits, is
    /// refused before anything is allocated for it.
    pub fn decode_payload(msg_type: u16, payload: &[u8]) -> Result<Message, ProtoError> {
        if payload.len() > MAX_PAYLOAD {
            return Err(ProtoError::Oversized(payload.len() as u64));
        }
        let mut r = Reader { buf: payload };
        let message = match msg_type {
            msg_type::CONTROL_PING => Message::ControlPing { seq: r.u64()? },
            msg_type::CONTROL_PONG => Message::ControlPong { seq: r.u64()?, uptime_ms: r.u64()? },
            msg_type::SPAWN_AGENT => {
                let bin = r.string()?;
                let arg_count = r.count(4)?;
                let mut args = Vec::with_capacity(arg_count);
                for _ in 0..arg_count {
                    args.push(r.string()?);
                }
                let env_count = r.count(8)?;
                let mut env = Vec::with_capacity(env_count);
                for _ in 0..env_count {
                    let key = r.string()?;
                    let value = r.string()?;
                    env.push((key, value));
                }
                let cwd = r.string()?;
                Message::SpawnAgent { bin, args, env, cwd, cols: r.u16()?, rows: r.u16()? }
            }
            msg_type::PTY_IN => Message::PtyIn { data: r.bytes()? },
            msg_type::PTY_OUT => Message::PtyOut { data: r.bytes()? },
            msg_type::RESIZE => Message::Resize { cols: r.u16()?, rows: r.u16()? },
            msg_type::SIGNAL => Message::Signal { signum: r.i32()? },
            msg_type::EXIT_STATUS => Message::ExitStatus { code: r.i32()?, signal: r.i32()? },
            msg_type::PROXY_CONNECT => Message::ProxyConnect { host: r.string()?, port: r.u16()? },
            msg_type::PROXY_CONNECT_ACK => {
                Message::ProxyConnectAck { ok: r.bool()?, reason: r.string()? }
            }
            msg_type::PROXY_DATA => Message::ProxyData { data: r.bytes()? },
            msg_type::PROXY_CLOSE => Message::ProxyClose,
            msg_type::SURFACE_FRAME => Message::SurfaceFrame {
                width: r.u32()?,
                height: r.u32()?,
                stride: r.u32()?,
                format: r.u32()?,
                pixels: r.bytes()?,
            },
            msg_type::TEMPLATE_READY => Message::TemplateReady,
            msg_type::RESUME_SEED => Message::ResumeSeed {
                entropy: r.array()?,
                epoch_ns: r.u64()?,
                generation: r.u64()?,
            },
            msg_type::RESUME_ACK => {
                Message::ResumeAck { generation: r.u64()?, clock_ok: r.bool()?, rng_ok: r.bool()? }
            }
            msg_type::CLOCK_SYNC => Message::ClockSync { epoch_ns: r.u64()? },
            msg_type::MOUNT_WORKSPACE => {
                Message::MountWorkspace { tag: r.string()?, target: r.string()?, read_only: r.bool()? }
            }
            msg_type::PROBE_GPU => Message::ProbeGpu,
            msg_type::PROBE_PCI_GPU => Message::ProbePciGpu { vendor: r.u16()?, device: r.u16()? },
            msg_type::GPU_ACK => Message::GpuAck { ok: r.bool()?, reason: r.string()? },
            msg_type::MOUNT_ACK => Message::MountAck { ok: r.bool()?, reason: r.string()? },
            msg_type::ACCEL_OPEN => {
                let tool = r.u8()?;
                let cwd_ino = r.u64()?;
                let mut budget = MAX_ACCEL_ARG_BYTES;
                let arg_count = r.count_at_most(4, MAX_ACCEL_ARGS, "accel arguments")?;
                let mut args = Vec::with_capacity(arg_count);
                for _ in 0..arg_count {
                    args.push(r.string_within(&mut budget, "accel argument bytes")?);
                }
                let target_count = r.count_at_most(12, MAX_ACCEL_TARGETS, "accel targets")?;
                let mut targets = Vec::with_capacity(target_count);
                for _ in 0..target_count {
                    targets.push(AccelTarget { ino: r.u64()?, display: r.string_within(&mut budget, "accel argument bytes")? });
                }
                Message::AccelOpen(AccelOpen {
                    tool,
                    cwd_ino,
                    args,
                    targets,
                    stdin_is_tty: r.bool()?,
                    stdout_is_tty: r.bool()?,
                    stdin_is_pipe_or_file: r.bool()?,
                    locale: r.string()?,
                    has_external_ignore_cfg: r.bool()?,
                    initial_credit: r.u32()?,
                })
            }
            msg_type::ACCEL_CREDIT => Message::AccelCredit { bytes: r.u32()? },
            msg_type::ACCEL_CANCEL => Message::AccelCancel,
            msg_type::ACCEL_EVENT => Message::AccelEvent(match r.u8()? {
                accel_subtag::STDOUT => AccelEventKind::Stdout(r.bytes()?),
                accel_subtag::STDERR => AccelEventKind::Stderr(r.bytes()?),
                accel_subtag::DONE => AccelEventKind::Done(r.i32()?),
                accel_subtag::FALLBACK => AccelEventKind::Fallback,
                other => return Err(ProtoError::BadSubtag(other)),
            }),
            msg_type::EXEC_OPEN => {
                const BYTES: &str = "exec argument bytes";
                let mut budget = MAX_EXEC_ARG_BYTES;
                let arg_count = r.count_at_most(4, MAX_EXEC_ARGS, "exec arguments")?;
                let mut argv = Vec::with_capacity(arg_count);
                for _ in 0..arg_count {
                    argv.push(r.string_within(&mut budget, BYTES)?);
                }
                let cwd = r.string_within(&mut budget, BYTES)?;
                let env_count = r.count_at_most(8, MAX_EXEC_ENV, "exec environment")?;
                let mut env = Vec::with_capacity(env_count);
                for _ in 0..env_count {
                    let key = r.string_within(&mut budget, BYTES)?;
                    env.push((key, r.string_within(&mut budget, BYTES)?));
                }
                Message::ExecOpen {
                    argv,
                    cwd,
                    env,
                    stdin_open: r.bool()?,
                    stdout_credit: r.u32()?,
                    stderr_credit: r.u32()?,
                }
            }
            msg_type::EXEC_ACK => {
                let ok = r.bool()?;
                let mut budget = MAX_EXEC_REASON;
                Message::ExecAck { ok, reason: r.string_within(&mut budget, "exec reason")? }
            }
            msg_type::EXEC_STDIN => Message::ExecStdin { data: r.chunk()? },
            msg_type::EXEC_STDIN_EOF => Message::ExecStdinEof,
            msg_type::EXEC_OUT => Message::ExecOut { port: r.port(EXEC_PORT_STDOUT)?, data: r.chunk()? },
            msg_type::EXEC_CREDIT => Message::ExecCredit { port: r.port(EXEC_PORT_STDIN)?, bytes: r.u32()? },
            msg_type::EXEC_EOF => Message::ExecEof { port: r.port(EXEC_PORT_STDOUT)? },
            msg_type::EXEC_SIGNAL => {
                let signum = r.i32()?;
                if !(1..=64).contains(&signum) {
                    return Err(ProtoError::LimitExceeded("exec signal number"));
                }
                Message::ExecSignal { signum }
            }
            msg_type::EXEC_EXIT => Message::ExecExit { code: r.i32()?, signal: r.i32()? },
            other => return Err(ProtoError::UnknownType(other)),
        };
        r.finish()?;
        Ok(message)
    }
}

/// Appends one whole frame to `out`. On an oversized payload `out` is left as
/// it was.
pub fn encode_frame_into(
    out: &mut Vec<u8>,
    stream_id: u32,
    message: &Message,
) -> Result<(), ProtoError> {
    let start = out.len();
    out.extend_from_slice(&MAGIC);
    put_u16(out, VERSION);
    put_u16(out, message.msg_type());
    put_u32(out, stream_id);
    put_u32(out, 0);
    message.encode_payload(out);
    let payload_len = out.len() - start - HEADER_LEN;
    if payload_len > MAX_PAYLOAD {
        out.truncate(start);
        return Err(ProtoError::Oversized(payload_len as u64));
    }
    out[start + 12..start + HEADER_LEN].copy_from_slice(&(payload_len as u32).to_le_bytes());
    Ok(())
}

/// One whole frame as bytes.
pub fn encode_frame(stream_id: u32, message: &Message) -> Result<Vec<u8>, ProtoError> {
    let mut out = Vec::new();
    encode_frame_into(&mut out, stream_id, message)?;
    Ok(out)
}

/// The most bytes of `data` one `PtyIn`, `PtyOut`, `ProxyData`, accel
/// output or exec data frame takes; senders split longer runs. Exec data
/// above it is refused.
pub const MAX_DATA_CHUNK: usize = 64 * 1024;

/// A frame header as read off the wire.
#[derive(Clone, Copy, Debug)]
struct Header {
    msg_type: u16,
    stream_id: u32,
    payload_len: usize,
}

fn parse_header(bytes: &[u8; HEADER_LEN]) -> Result<Header, ProtoError> {
    let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if magic != MAGIC {
        return Err(ProtoError::BadMagic(magic));
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != VERSION {
        return Err(ProtoError::BadVersion(version));
    }
    let payload_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if payload_len as usize > MAX_PAYLOAD {
        return Err(ProtoError::Oversized(u64::from(payload_len)));
    }
    Ok(Header {
        msg_type: u16::from_le_bytes([bytes[6], bytes[7]]),
        stream_id: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        payload_len: payload_len as usize,
    })
}

/// Turns a byte stream that arrives in arbitrary pieces back into frames.
///
/// Feed it whatever a read returned with [`push`](Self::push), then call
/// [`next_frame`](Self::next_frame) until it gives `Ok(None)`. A framing
/// error means the stream lost sync: the decoder keeps returning that error,
/// and the connection is to be closed.
///
/// It buffers at most one frame beyond what was pushed: a header announcing
/// more than [`MAX_PAYLOAD`] is refused when the header arrives, before any
/// of its payload is kept.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// Bytes at the front of `buf` already handed out as frames.
    consumed: usize,
    failed: Option<ProtoError>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds bytes read from the transport.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.failed.is_some() {
            return;
        }
        if self.consumed > 0 && self.consumed == self.buf.len() {
            self.buf.clear();
            self.consumed = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes pushed but not yet returned as a frame.
    pub fn pending(&self) -> usize {
        self.buf.len() - self.consumed
    }

    /// The next whole frame, `Ok(None)` when more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, ProtoError> {
        if let Some(err) = &self.failed {
            return Err(err.clone());
        }
        let avail = &self.buf[self.consumed..];
        if avail.len() < HEADER_LEN {
            self.compact();
            return Ok(None);
        }
        let mut header_bytes = [0u8; HEADER_LEN];
        header_bytes.copy_from_slice(&avail[..HEADER_LEN]);
        let header = match parse_header(&header_bytes) {
            Ok(header) => header,
            Err(err) => return Err(self.fail(err)),
        };
        if avail.len() < HEADER_LEN + header.payload_len {
            self.compact();
            return Ok(None);
        }
        let payload = &avail[HEADER_LEN..HEADER_LEN + header.payload_len];
        let message = match Message::decode_payload(header.msg_type, payload) {
            Ok(message) => message,
            Err(err) => return Err(self.fail(err)),
        };
        self.consumed += HEADER_LEN + header.payload_len;
        Ok(Some(Frame { stream_id: header.stream_id, message }))
    }

    fn fail(&mut self, err: ProtoError) -> ProtoError {
        self.failed = Some(err.clone());
        self.buf = Vec::new();
        self.consumed = 0;
        err
    }

    /// Drops the bytes already handed out, so a long-lived decoder's buffer
    /// stays the size of what is still pending.
    fn compact(&mut self) {
        if self.consumed > 0 {
            self.buf.drain(..self.consumed);
            self.consumed = 0;
        }
    }
}

/// Blocking helpers over `std::io` streams.
#[cfg(feature = "std")]
pub mod io {
    use super::*;
    use std::io::{self, Read, Write};

    /// Writes one frame and flushes.
    pub fn write_frame<W: Write>(w: &mut W, stream_id: u32, message: &Message) -> io::Result<()> {
        let bytes = encode_frame(stream_id, message)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        w.write_all(&bytes)?;
        w.flush()
    }

    /// Reads until one frame is complete. `Ok(None)` is a clean end of stream
    /// on a frame boundary; an end inside a frame is `UnexpectedEof`.
    pub fn read_frame<R: Read>(r: &mut R, decoder: &mut FrameDecoder) -> io::Result<Option<Frame>> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => return Ok(Some(frame)),
                Ok(None) => {}
                Err(err) => return Err(io::Error::new(io::ErrorKind::InvalidData, err)),
            }
            let n = match r.read(&mut chunk) {
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if n == 0 {
                return if decoder.pending() == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended inside a frame"))
                };
            }
            decoder.push(&chunk[..n]);
        }
    }
}

#[cfg(test)]
mod tests;

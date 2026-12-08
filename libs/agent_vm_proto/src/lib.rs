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
//! conversations over the one transport: [`STREAM_CONTROL`] for pings, one id
//! per agent PTY, one id per proxied connection.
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

/// The four bytes every frame starts with.
pub const MAGIC: [u8; 4] = *b"MAVM";
/// The protocol version this crate speaks.
pub const VERSION: u16 = 1;
/// Bytes in a frame header.
pub const HEADER_LEN: usize = 16;
/// The largest payload a frame may carry (16 MiB).
pub const MAX_PAYLOAD: usize = 16 << 20;

/// The stream pings and pongs travel on.
pub const STREAM_CONTROL: u32 = 0;
/// The stream of the first agent PTY, by convention.
pub const STREAM_PTY: u32 = 1;
/// The stream guest surfaces arrive on.
pub const STREAM_SURFACE: u32 = 2;
/// Proxied connections take ids from here upward.
pub const STREAM_PROXY_BASE: u32 = 0x100;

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
        }
    }

    /// Decodes the payload of a frame of type `msg_type`.
    pub fn decode_payload(msg_type: u16, payload: &[u8]) -> Result<Message, ProtoError> {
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

/// The most bytes of `data` one `PtyIn`, `PtyOut` or `ProxyData` frame takes;
/// senders split longer runs.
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
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    /// One of every message variant, with empty and non-empty fields.
    fn every_message() -> Vec<Message> {
        vec![
            Message::ControlPing { seq: 7 },
            Message::ControlPong { seq: u64::MAX, uptime_ms: 123_456 },
            Message::SpawnAgent {
                bin: "codex".to_string(),
                args: vec!["exec".to_string(), "--flag".to_string(), String::new()],
                env: vec![
                    ("HTTP_PROXY".to_string(), "http://127.0.0.1:8080".to_string()),
                    ("EMPTY".to_string(), String::new()),
                ],
                cwd: "/workspace".to_string(),
                cols: 120,
                rows: 40,
            },
            Message::SpawnAgent {
                bin: String::new(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: String::new(),
                cols: 0,
                rows: 0,
            },
            Message::PtyIn { data: b"ls -la\r".to_vec() },
            Message::PtyOut { data: vec![0, 27, b'[', b'1', b'm', 255] },
            Message::PtyOut { data: Vec::new() },
            Message::Resize { cols: 80, rows: 24 },
            Message::Signal { signum: SIGINT },
            Message::Signal { signum: SIGKILL },
            Message::ExitStatus { code: 0, signal: 0 },
            Message::ExitStatus { code: -1, signal: SIGTERM },
            Message::ProxyConnect { host: "api.example.com".to_string(), port: 443 },
            Message::ProxyConnectAck { ok: true, reason: String::new() },
            Message::ProxyConnectAck { ok: false, reason: "host not on the allow-list".to_string() },
            Message::ProxyData { data: (0..=255u8).collect() },
            Message::ProxyClose,
            Message::SurfaceFrame {
                width: 2,
                height: 2,
                stride: 8,
                format: SURFACE_FORMAT_XRGB8888,
                pixels: (0..16u8).collect(),
            },
        ]
    }

    fn decode_all(decoder: &mut FrameDecoder) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Some(frame) = decoder.next_frame().expect("valid stream") {
            frames.push(frame);
        }
        frames
    }

    #[test]
    fn round_trip_every_message_variant() {
        for (index, message) in every_message().into_iter().enumerate() {
            let stream_id = 0x1000 + index as u32;
            let bytes = encode_frame(stream_id, &message).expect("encodes");
            assert_eq!(&bytes[..4], b"MAVM", "magic of {message:?}");
            assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), VERSION);
            assert_eq!(
                u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize,
                bytes.len() - HEADER_LEN,
                "payload length of {message:?}"
            );
            let mut decoder = FrameDecoder::new();
            decoder.push(&bytes);
            let frame = decoder.next_frame().expect("decodes").expect("one frame");
            assert_eq!(frame, Frame { stream_id, message });
            assert_eq!(decoder.next_frame(), Ok(None));
            assert_eq!(decoder.pending(), 0);
        }
    }

    #[test]
    fn partial_one_byte_chunked_decode() {
        let messages = every_message();
        let mut wire = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            encode_frame_into(&mut wire, index as u32, message).expect("encodes");
        }
        let mut decoder = FrameDecoder::new();
        let mut frames = Vec::new();
        for byte in &wire {
            decoder.push(core::slice::from_ref(byte));
            frames.extend(decode_all(&mut decoder));
        }
        assert_eq!(frames.len(), messages.len());
        for (index, (frame, message)) in frames.iter().zip(&messages).enumerate() {
            assert_eq!(frame.stream_id, index as u32);
            assert_eq!(&frame.message, message);
        }
        assert_eq!(decoder.pending(), 0);
    }

    #[test]
    fn coalesced_multi_frame_decode() {
        let messages = every_message();
        let mut wire = Vec::new();
        for message in &messages {
            encode_frame_into(&mut wire, 9, message).expect("encodes");
        }
        // Everything in one push, then again split at an odd place inside a
        // header, so one push ends mid-frame and the next finishes it.
        let mut decoder = FrameDecoder::new();
        decoder.push(&wire);
        let frames = decode_all(&mut decoder);
        assert_eq!(frames.iter().map(|f| f.message.clone()).collect::<Vec<_>>(), messages);

        let split = wire.len() / 2 + 3;
        let mut decoder = FrameDecoder::new();
        decoder.push(&wire[..split]);
        let mut frames = decode_all(&mut decoder);
        assert!(frames.len() < messages.len());
        decoder.push(&wire[split..]);
        frames.extend(decode_all(&mut decoder));
        assert_eq!(frames.iter().map(|f| f.message.clone()).collect::<Vec<_>>(), messages);
    }

    #[test]
    fn oversized_payload_rejection() {
        // Decoder: the header alone is enough to refuse, no payload buffered.
        let mut header = Vec::new();
        header.extend_from_slice(&MAGIC);
        header.extend_from_slice(&VERSION.to_le_bytes());
        header.extend_from_slice(&msg_type::PTY_OUT.to_le_bytes());
        header.extend_from_slice(&1u32.to_le_bytes());
        header.extend_from_slice(&((MAX_PAYLOAD as u32) + 1).to_le_bytes());
        let mut decoder = FrameDecoder::new();
        decoder.push(&header);
        assert_eq!(decoder.next_frame(), Err(ProtoError::Oversized(MAX_PAYLOAD as u64 + 1)));
        // The stream is out of sync from here: later bytes change nothing.
        decoder.push(&encode_frame(0, &Message::ProxyClose).unwrap());
        assert_eq!(decoder.next_frame(), Err(ProtoError::Oversized(MAX_PAYLOAD as u64 + 1)));
        assert_eq!(decoder.pending(), 0);

        // Exactly the limit is a valid length.
        let mut header_at_limit = header.clone();
        header_at_limit[12..16].copy_from_slice(&(MAX_PAYLOAD as u32).to_le_bytes());
        let mut decoder = FrameDecoder::new();
        decoder.push(&header_at_limit);
        assert_eq!(decoder.next_frame(), Ok(None));

        // Encoder: refuses, and leaves the output as it was.
        let too_big = Message::PtyOut { data: vec![0u8; MAX_PAYLOAD] };
        let mut out = vec![1, 2, 3];
        assert_eq!(
            encode_frame_into(&mut out, 1, &too_big),
            Err(ProtoError::Oversized(MAX_PAYLOAD as u64 + 4))
        );
        assert_eq!(out, vec![1, 2, 3]);
    }

    #[test]
    fn bad_magic_and_version_rejection() {
        let good = encode_frame(3, &Message::ControlPing { seq: 1 }).unwrap();

        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        let mut decoder = FrameDecoder::new();
        decoder.push(&bad_magic);
        assert_eq!(decoder.next_frame(), Err(ProtoError::BadMagic(*b"XAVM")));
        assert_eq!(decoder.next_frame(), Err(ProtoError::BadMagic(*b"XAVM")));

        let mut bad_version = good.clone();
        bad_version[4..6].copy_from_slice(&2u16.to_le_bytes());
        let mut decoder = FrameDecoder::new();
        decoder.push(&bad_version);
        assert_eq!(decoder.next_frame(), Err(ProtoError::BadVersion(2)));

        // Plain text on the wire (an HTTP client on the wrong port).
        let mut decoder = FrameDecoder::new();
        decoder.push(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(decoder.next_frame(), Err(ProtoError::BadMagic(*b"GET ")));
    }

    #[test]
    fn malformed_payload_rejection() {
        fn frame_with(msg_type: u16, payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&MAGIC);
            out.extend_from_slice(&VERSION.to_le_bytes());
            out.extend_from_slice(&msg_type.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
            out
        }
        fn decode(bytes: &[u8]) -> Result<Option<Frame>, ProtoError> {
            let mut decoder = FrameDecoder::new();
            decoder.push(bytes);
            decoder.next_frame()
        }

        assert_eq!(decode(&frame_with(999, &[])), Err(ProtoError::UnknownType(999)));
        // A ping needs 8 bytes.
        assert_eq!(decode(&frame_with(msg_type::CONTROL_PING, &[1, 2, 3])), Err(ProtoError::Truncated));
        // A ping followed by junk.
        assert_eq!(
            decode(&frame_with(msg_type::CONTROL_PING, &[0; 9])),
            Err(ProtoError::TrailingBytes(1))
        );
        // A byte run that claims more than the payload holds.
        let mut lying = Vec::new();
        lying.extend_from_slice(&1000u32.to_le_bytes());
        lying.extend_from_slice(b"abc");
        assert_eq!(decode(&frame_with(msg_type::PTY_OUT, &lying)), Err(ProtoError::Truncated));
        // An argument count far above what the payload could hold: refused
        // without allocating for it.
        let mut spawn = Vec::new();
        spawn.extend_from_slice(&0u32.to_le_bytes());
        spawn.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode(&frame_with(msg_type::SPAWN_AGENT, &spawn)), Err(ProtoError::Truncated));
        // A host name that is not UTF-8.
        let mut connect = Vec::new();
        connect.extend_from_slice(&2u32.to_le_bytes());
        connect.extend_from_slice(&[0xff, 0xfe]);
        connect.extend_from_slice(&443u16.to_le_bytes());
        assert_eq!(decode(&frame_with(msg_type::PROXY_CONNECT, &connect)), Err(ProtoError::BadUtf8));
        // A boolean that is neither 0 nor 1.
        let mut ack = vec![2u8];
        ack.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode(&frame_with(msg_type::PROXY_CONNECT_ACK, &ack)), Err(ProtoError::BadBool(2)));
    }

    #[test]
    fn surface_geometry_is_checked() {
        let xrgb = SURFACE_FORMAT_XRGB8888;
        assert_eq!(check_surface(2, 2, 8, xrgb, 16), Ok(()));
        // A padded stride: the last row may stop at its last pixel.
        assert_eq!(check_surface(2, 2, 12, SURFACE_FORMAT_RGBA8888, 20), Ok(()));
        assert!(check_surface(2, 2, 12, xrgb, 19).is_err(), "one byte short");
        assert!(check_surface(2, 2, 7, xrgb, 16).is_err(), "stride below a row");
        assert!(check_surface(0, 2, 8, xrgb, 16).is_err(), "no width");
        assert!(check_surface(2, 2, 8, 7, 16).is_err(), "unknown format");
        assert!(check_surface(MAX_SURFACE_DIM + 1, 1, u32::MAX, xrgb, usize::MAX).is_err());
        // Numbers whose product overflows 32 bits are still judged right.
        assert!(check_surface(MAX_SURFACE_DIM, MAX_SURFACE_DIM, u32::MAX, xrgb, 1 << 20).is_err());
    }

    #[cfg(feature = "std")]
    #[test]
    fn io_helpers_read_frames_and_report_a_cut_stream() {
        let mut wire = Vec::new();
        io::write_frame(&mut wire, 1, &Message::Resize { cols: 100, rows: 30 }).unwrap();
        io::write_frame(&mut wire, 1, &Message::PtyIn { data: b"x".to_vec() }).unwrap();

        let mut decoder = FrameDecoder::new();
        let mut reader = std::io::Cursor::new(wire.clone());
        let first = io::read_frame(&mut reader, &mut decoder).unwrap().unwrap();
        assert_eq!(first.message, Message::Resize { cols: 100, rows: 30 });
        let second = io::read_frame(&mut reader, &mut decoder).unwrap().unwrap();
        assert_eq!(second.message, Message::PtyIn { data: b"x".to_vec() });
        assert!(io::read_frame(&mut reader, &mut decoder).unwrap().is_none(), "clean end");

        let mut decoder = FrameDecoder::new();
        let mut cut = std::io::Cursor::new(wire[..wire.len() - 1].to_vec());
        io::read_frame(&mut cut, &mut decoder).unwrap().unwrap();
        let err = io::read_frame(&mut cut, &mut decoder).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }
}

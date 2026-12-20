//! An RFC 8441 stream driven by the WebSocket worker. Use the same HTTP/2
//! frame decoder, HPACK contexts, settings and credit accounting as Fetch.
use super::*;
use crate::h2::Frames;
use crate::{Headers, WsStream};
use std::io::Read;
use std::time::Duration;

pub(crate) struct Tunnel<'a> {
    socket: &'a mut dyn WsStream,
    protocol: Protocol,
    frames: Frames,
    id: u32,
    output: Vec<u8>,
    written: usize,
    consumed: usize,
    waiting_for_credit: bool,
}

fn invalid(error: NetError) -> io::Error {
    match error {
        NetError::Io(e) => e,
        e => io::Error::new(io::ErrorKind::InvalidData, e),
    }
}

impl Protocol {
    pub(super) fn open_websocket(
        &mut self, w: &mut impl Write, mut req: RawHttpRequest, limits: NetLimits,
    ) -> Result<u32, NetError> {
        if !self.enable_connect_protocol || !self.can_open() {
            return Err(NetError::InvalidHttp("extended CONNECT unavailable"));
        }
        let scheme = match req.url.scheme() {
            "wss" => "https",
            "ws" => "http",
            _ => return Err(NetError::InvalidHttp("invalid WebSocket URL")),
        };
        req.url.set_protocol(scheme);
        crate::http::validate_request(&req, &limits)?;
        let fields = headers::request(&req, &limits, self.max_header_list, self.profile)?;
        let id = self.next_id;
        self.open_stream(w, req, limits, Reply::Tunnel, fields)?;
        Ok(id)
    }
}

impl<'a> Tunnel<'a> {
    pub(crate) fn new(socket: &'a mut dyn WsStream, profile: H2Profile) -> io::Result<Self> {
        let mut protocol = Protocol::with_profile(profile);
        let mut output = Vec::new();
        protocol.preface(&mut output, NetLimits::default().max_head_bytes).map_err(invalid)?;
        Ok(Self {
            socket, protocol, frames: Frames::default(), id: 0, output, written: 0, consumed: 0,
            waiting_for_credit: false,
        })
    }

    /// Wait for the peer preface before sending any request headers. None
    /// allows a new HTTP/1 connection only if CONNECT was never attempted.
    pub(crate) fn connect(
        &mut self, req: RawHttpRequest, limits: NetLimits, mut check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<Option<Headers>> {
        loop {
            check()?;
            if self.protocol.peer_settings {
                if !self.protocol.enable_connect_protocol {
                    self.flush()?;
                    return Ok(None);
                }
                if self.protocol.can_open() {
                    self.id = self.protocol.open_websocket(&mut self.output, req, limits).map_err(invalid)?;
                    break;
                }
                if self.protocol.draining() {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
            }
            self.progress()?;
        }
        loop {
            check()?;
            let stream = self.stream()?;
            if let Some(response) = stream.response.as_mut() {
                if !(200..300).contains(&response.status) || (stream.remote_end && response.body.is_empty()) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "extended CONNECT rejected"));
                }
                return Ok(Some(std::mem::take(&mut response.headers)));
            }
            self.progress()?;
        }
    }

    fn stream(&mut self) -> io::Result<&mut Stream> {
        self.protocol.streams.get_mut(&self.id).ok_or_else(|| io::ErrorKind::ConnectionReset.into())
    }

    fn progress(&mut self) -> io::Result<()> {
        match self.pump() {
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => Ok(()),
            result => result,
        }
    }

    fn pump(&mut self) -> io::Result<()> {
        self.flush()?;
        let mut buf = [0; FRAME_SIZE];
        let n = self.socket.read(&mut buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.frames.feed(&buf[..n], &mut self.protocol, &mut self.output, &mut Vec::new()).map_err(invalid)?;
        self.flush()
    }

    pub(crate) fn end(&mut self, clean: bool) -> io::Result<()> {
        if self.protocol.remove(self.id).is_some() {
            if clean {
                write_frame(&mut self.output, DATA, END_STREAM, self.id, &[])?;
            } else {
                write_frame(&mut self.output, RST_STREAM, 0, self.id, &CANCEL.to_be_bytes())?;
            }
        }
        self.flush()
    }
}

impl Read for Tunnel<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() { return Ok(0); }
        let waiting = self.waiting_for_credit;
        let stream = self.stream()?;
        // Even after the peer half-closes, WINDOW_UPDATE can unblock our Close.
        if (!stream.remote_end || waiting) && stream.response.as_ref().unwrap().body.is_empty() {
            self.pump()?;
        }
        let offset = self.consumed;
        let stream = self.stream()?;
        let body = &mut stream.response.as_mut().unwrap().body;
        let n = out.len().min(body.len() - offset);
        if n == 0 && (!stream.remote_end || waiting) {
            // A control frame may have granted credit. Yield to the sender.
            return Err(io::ErrorKind::WouldBlock.into());
        }
        out[..n].copy_from_slice(&body[offset..offset + n]);
        self.consumed = if offset + n == body.len() {
            body.clear();
            0
        } else {
            offset + n
        };
        Ok(n)
    }
}

impl Write for Tunnel<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() { return Ok(0); }
        // Never re-encode bytes accepted before a short TLS write. Keep at
        // most one outbound DATA frame while the WebSocket writer is stalled.
        self.flush()?;
        let stream = self.protocol.streams.get_mut(&self.id).ok_or(io::ErrorKind::ConnectionReset)?;
        let n = send_data(
            &mut self.output, self.id, &mut self.protocol.send_window, &mut stream.send_window, data, false,
        )?;
        self.waiting_for_credit = n == 0;
        if self.waiting_for_credit {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        while self.written < self.output.len() {
            let n = self.socket.write(&self.output[self.written..])?;
            if n == 0 { return Err(io::ErrorKind::WriteZero.into()); }
            self.written += n;
        }
        self.output.clear();
        self.written = 0;
        self.socket.flush()
    }
}

impl WsStream for Tunnel<'_> {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(timeout)
    }

    fn shutdown(&mut self) {
        let _ = self.end(false);
    }
}

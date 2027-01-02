#![forbid(unsafe_code)]

//! The server's side of an HTTP/2 connection that carries one WebSocket, opened by an extended
//! CONNECT (RFC 8441). A browser dials such a connection for each of its WebSockets, so this one
//! serves a single stream, and takes back the credit for bytes only once they are read: a
//! handler that does not read holds the browser up, as over TCP.

use makepad_compact_str::CompactStr;
use makepad_web_net::{h3::qpack, Headers, NetLimits};
use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const PING: u8 = 6;
const GOAWAY: u8 = 7;
const WINDOW_UPDATE: u8 = 8;
const CONTINUATION: u8 = 9;

/// On DATA and HEADERS; on SETTINGS and PING the same bit is ACK.
const END_STREAM: u8 = 1;
const ACK: u8 = 1;
const END_HEADERS: u8 = 4;
const PADDED: u8 = 8;
const PRIORITY: u8 = 32;

const INITIAL_WINDOW_SIZE: u16 = 4;
const ENABLE_CONNECT_PROTOCOL: u16 = 8;

/// The largest payload an endpoint takes unless it says otherwise.
const FRAME_SIZE: usize = 16384;
const PROTOCOL_ERROR: u32 = 1;

/// RFC 7541 Appendix A, from index 1.
const STATIC: [(&str, &str); 61] = [
    (":authority", ""), (":method", "GET"), (":method", "POST"), (":path", "/"), (":path", "/index.html"),
    (":scheme", "http"), (":scheme", "https"), (":status", "200"), (":status", "204"), (":status", "206"),
    (":status", "304"), (":status", "400"), (":status", "404"), (":status", "500"), ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"), ("accept-language", ""), ("accept-ranges", ""), ("accept", ""),
    ("access-control-allow-origin", ""), ("age", ""), ("allow", ""), ("authorization", ""), ("cache-control", ""),
    ("content-disposition", ""), ("content-encoding", ""), ("content-language", ""), ("content-length", ""),
    ("content-location", ""), ("content-range", ""), ("content-type", ""), ("cookie", ""), ("date", ""), ("etag", ""),
    ("expect", ""), ("expires", ""), ("from", ""), ("host", ""), ("if-match", ""), ("if-modified-since", ""),
    ("if-none-match", ""), ("if-range", ""), ("if-unmodified-since", ""), ("last-modified", ""), ("link", ""),
    ("location", ""), ("max-forwards", ""), ("proxy-authenticate", ""), ("proxy-authorization", ""), ("range", ""),
    ("referer", ""), ("refresh", ""), ("retry-after", ""), ("server", ""), ("set-cookie", ""),
    ("strict-transport-security", ""), ("transfer-encoding", ""), ("user-agent", ""), ("vary", ""), ("via", ""),
    ("www-authenticate", ""),
];

fn bad(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// An integer with an `n`-bit prefix (RFC 7541 §5.1).
fn read_int(b: &mut &[u8], n: u32) -> Option<usize> {
    let (&first, mut rest) = b.split_first()?;
    let mask = (1usize << n) - 1;
    let mut value = first as usize & mask;
    if value == mask {
        for shift in (0..28).step_by(7) {
            let (&byte, tail) = rest.split_first()?;
            rest = tail;
            value += (byte as usize & 127) << shift;
            if byte & 128 == 0 {
                *b = rest;
                return Some(value);
            }
        }
        return None;
    }
    *b = rest;
    Some(value)
}

fn write_int(out: &mut Vec<u8>, tag: u8, n: u32, mut value: usize) {
    let mask = (1usize << n) - 1;
    if value < mask {
        return out.push(tag | value as u8);
    }
    out.push(tag | mask as u8);
    value -= mask;
    while value >= 128 {
        out.push(value as u8 | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A string literal (RFC 7541 §5.2), one `char` for each byte.
fn read_string(b: &mut &[u8], limits: &NetLimits) -> Option<CompactStr> {
    let huffman = b.first()? & 128 != 0;
    let len = read_int(b, 7)?;
    let (bytes, rest) = b.split_at_checked(len)?;
    *b = rest;
    if !huffman {
        return Some(bytes.iter().map(|&b| char::from(b)).collect());
    }
    // QPACK has HPACK's strings: a section of one field, `x`, with this value.
    let mut section = vec![0, 0, 0x21, b'x'];
    write_int(&mut section, 128, 7, len);
    section.extend_from_slice(bytes);
    Some(qpack::decode(&section, limits).ok()?.pop()?.1)
}

/// The fields of a connection's first header block. The client's dynamic table starts empty
/// with it, newest entry first.
fn read_fields(mut b: &[u8], limits: &NetLimits) -> Option<Headers> {
    let mut table: VecDeque<(CompactStr, CompactStr)> = VecDeque::new();
    let mut fields = Headers::new();
    while let Some(&first) = b.first() {
        let entry = |index: usize, table: &VecDeque<(CompactStr, CompactStr)>| match index.checked_sub(1)? {
            i if i < STATIC.len() => Some((CompactStr::from_static(STATIC[i].0), CompactStr::from_static(STATIC[i].1))),
            i => table.get(i - STATIC.len()).cloned(),
        };
        let (index, keep) = match first {
            128.. => {
                fields.push(entry(read_int(&mut b, 7)?, &table)?);
                continue;
            }
            64.. => (read_int(&mut b, 6)?, true),
            32.. => {
                // What the table may hold: less than the client keeps is never referred to.
                read_int(&mut b, 5)?;
                continue;
            }
            _ => (read_int(&mut b, 4)?, false),
        };
        let name = if index == 0 { read_string(&mut b, limits)? } else { entry(index, &table)?.0 };
        let field = (name, read_string(&mut b, limits)?);
        if keep {
            table.push_front(field.clone());
        }
        fields.push(field);
    }
    Some(fields)
}

/// A header block of literals without indexing, which need no table on either side.
fn write_fields(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut block = Vec::new();
    for (name, value) in fields {
        block.push(0);
        for text in [name.to_ascii_lowercase().as_str(), value] {
            write_int(&mut block, 0, 7, text.len());
            block.extend_from_slice(text.as_bytes());
        }
    }
    block
}

pub(super) struct Tunnel<'a> {
    conn: &'a mut BufReader<TcpStream>,
    /// The stream's identifier, 0 before its request.
    id: u32,
    /// Received and not yet read.
    input: VecDeque<u8>,
    /// Bytes read since the client last got credit for them.
    read: u32,
    /// The client sends no more.
    ended: bool,
    /// What the client takes: on the connection, on the stream, and on a new stream.
    connection_credit: i64,
    stream_credit: i64,
    initial_credit: i64,
}

impl<'a> Tunnel<'a> {
    /// Answers the client's preface, whose first line and empty line are read, and reads its
    /// request: the pseudo-header fields first, the cookie in one field.
    pub fn accept(conn: &'a mut BufReader<TcpStream>) -> io::Result<(Self, Headers)> {
        let mut rest = [0; 6];
        conn.read_exact(&mut rest)?;
        if rest != *b"SM\r\n\r\n" {
            return Err(bad("HTTP/2 preface"));
        }
        let mut tunnel = Self {
            conn, id: 0, input: VecDeque::new(), read: 0, ended: false,
            connection_credit: 65535, stream_credit: 65535, initial_credit: 65535,
        };
        let mut settings = ENABLE_CONNECT_PROTOCOL.to_be_bytes().to_vec();
        settings.extend_from_slice(&1u32.to_be_bytes());
        tunnel.send(SETTINGS, 0, 0, &settings)?;
        let block = loop {
            if let Some(block) = tunnel.frame()? {
                break block;
            }
        };
        let mut fields = read_fields(&block, &NetLimits::default()).ok_or_else(|| bad("header block"))?;
        // RFC 9113 §8.2.3: a cookie may come in crumbs.
        let crumbs: Vec<CompactStr> = fields.iter().filter(|(k, _)| k == "cookie").map(|(_, v)| v.clone()).collect();
        if crumbs.len() > 1 {
            fields.retain(|(k, _)| k != "cookie");
            fields.push(("cookie".into(), crumbs.join("; ").into()));
        }
        Ok((tunnel, fields))
    }

    /// The final answer to the request. Any status but a 2xx ends the stream.
    pub fn answer(&mut self, status: u16, fields: &[(&str, &str)]) -> io::Result<()> {
        let status_text = status.to_string();
        let mut all = vec![(":status", status_text.as_str())];
        all.extend_from_slice(fields);
        let block = write_fields(&all);
        if block.len() > FRAME_SIZE {
            return Err(bad("response fields"));
        }
        let end = if (200..300).contains(&status) { 0 } else { END_STREAM };
        self.send(HEADERS, END_HEADERS | end, self.id, &block)
    }

    /// Ends the server's half of the stream.
    pub fn finish(&mut self) -> io::Result<()> {
        self.send(DATA, END_STREAM, self.id, &[])
    }

    pub fn reset(&mut self) -> io::Result<()> {
        self.send(RST_STREAM, 0, self.id, &PROTOCOL_ERROR.to_be_bytes())
    }

    fn send(&mut self, kind: u8, flags: u8, id: u32, payload: &[u8]) -> io::Result<()> {
        let [_, size @ ..] = (payload.len() as u32).to_be_bytes();
        let mut frame = Vec::with_capacity(9 + payload.len());
        frame.extend_from_slice(&size);
        frame.extend_from_slice(&[kind, flags]);
        frame.extend_from_slice(&id.to_be_bytes());
        frame.extend_from_slice(payload);
        self.conn.get_mut().write_all(&frame)
    }

    /// Takes the next frame, a whole header block as one: the block of the request.
    fn frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        let (kind, flags, id, payload) = self.receive()?;
        match kind {
            DATA if id == self.id && !self.ended => {
                let data = unpadded(flags, &payload)?;
                self.input.extend(data);
                self.ended = flags & END_STREAM != 0;
                // Padding counts as read.
                self.read += (payload.len() - data.len()) as u32;
            }
            HEADERS if self.id == 0 && id % 2 == 1 => {
                let mut first = unpadded(flags, &payload)?;
                if flags & PRIORITY != 0 {
                    first = first.get(5..).ok_or_else(|| bad("priority"))?;
                }
                let mut block = Vec::new();
                append_header_fragment(&mut block, first)?;
                let mut last = flags;
                while last & END_HEADERS == 0 {
                    let (kind, flags, next, more) = self.receive()?;
                    if (kind, next) != (CONTINUATION, id) {
                        return Err(bad("interrupted header block"));
                    }
                    append_header_fragment(&mut block, &more)?;
                    last = flags;
                }
                (self.id, self.ended, self.stream_credit) = (id, flags & END_STREAM != 0, self.initial_credit);
                return Ok(Some(block));
            }
            SETTINGS if flags & ACK == 0 => {
                for setting in payload.chunks_exact(6) {
                    let value = u32::from_be_bytes([setting[2], setting[3], setting[4], setting[5]]);
                    if u16::from_be_bytes([setting[0], setting[1]]) == INITIAL_WINDOW_SIZE {
                        // It moves the window of the open stream too (RFC 9113 §6.9.2).
                        self.stream_credit += i64::from(value) - self.initial_credit;
                        self.initial_credit = value.into();
                    }
                }
                self.send(SETTINGS, ACK, 0, &[])?;
            }
            PING if flags & ACK == 0 => self.send(PING, ACK, 0, &payload)?,
            WINDOW_UPDATE => {
                let credit = i64::from(read_u31(payload.try_into().map_err(|_| bad("window update"))?));
                match id {
                    0 => self.connection_credit += credit,
                    id if id == self.id => self.stream_credit += credit,
                    _ => {}
                }
            }
            RST_STREAM if id == self.id => return Err(io::ErrorKind::ConnectionReset.into()),
            GOAWAY => return Err(io::ErrorKind::ConnectionAborted.into()),
            _ => {}
        }
        Ok(None)
    }

    fn receive(&mut self) -> io::Result<(u8, u8, u32, Vec<u8>)> {
        let mut head = [0; 9];
        self.conn.read_exact(&mut head)?;
        let [a, b, c, kind, flags, id @ ..] = head;
        let len = u32::from_be_bytes([0, a, b, c]) as usize;
        if len > FRAME_SIZE {
            return Err(bad("frame size"));
        }
        let mut payload = vec![0; len];
        self.conn.read_exact(&mut payload)?;
        Ok((kind, flags, read_u31(id), payload))
    }
}

/// Stream IDs and WINDOW_UPDATE increments both reserve the top bit.
fn read_u31(bytes: [u8; 4]) -> u32 {
    u32::from_be_bytes(bytes) & 0x7fff_ffff
}

fn append_header_fragment(block: &mut Vec<u8>, fragment: &[u8]) -> io::Result<()> {
    if fragment.len() > NetLimits::default().max_head_bytes.saturating_sub(block.len()) {
        return Err(bad("header block too large"));
    }
    block.extend_from_slice(fragment);
    Ok(())
}

/// A DATA or HEADERS payload without its padding.
fn unpadded(flags: u8, payload: &[u8]) -> io::Result<&[u8]> {
    if flags & PADDED == 0 {
        return Ok(payload);
    }
    let (&pad, data) = payload.split_first().ok_or_else(|| bad("padding"))?;
    data.get(..data.len().wrapping_sub(pad as usize)).ok_or_else(|| bad("padding"))
}

impl Read for Tunnel<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.input.is_empty() && !self.ended {
            self.frame()?;
        }
        let n = out.len().min(self.input.len());
        for (to, from) in out.iter_mut().zip(self.input.drain(..n)) { *to = from; }
        self.read += n as u32;
        if self.input.is_empty() && !self.ended && self.read > 0 {
            let credit = std::mem::take(&mut self.read).to_be_bytes();
            self.send(WINDOW_UPDATE, 0, 0, &credit)?;
            self.send(WINDOW_UPDATE, 0, self.id, &credit)?;
        }
        Ok(n)
    }
}

impl Write for Tunnel<'_> {
    /// Waits for credit from the client when it has given none, and keeps what it sends meanwhile.
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        while self.connection_credit.min(self.stream_credit) <= 0 {
            self.frame()?;
        }
        let credit = self.connection_credit.min(self.stream_credit).min(FRAME_SIZE as i64) as usize;
        let n = data.len().min(credit);
        self.send(DATA, 0, self.id, &data[..n])?;
        self.connection_credit -= n as i64;
        self.stream_credit -= n as i64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_ids_and_window_increments_ignore_the_reserved_bit() {
        assert_eq!(read_u31(0x8000_0001u32.to_be_bytes()), 1);
        assert_eq!(read_u31([0xff; 4]), 0x7fff_ffff);
    }

    #[test]
    fn header_fragments_share_one_limit() {
        let limit = NetLimits::default().max_head_bytes;
        let mut block = Vec::new();
        for fragment in vec![0; limit].chunks(FRAME_SIZE) {
            append_header_fragment(&mut block, fragment).unwrap();
        }
        assert_eq!(append_header_fragment(&mut block, &[0]).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(block.len(), limit);
    }

    #[test]
    fn field_blocks_decode_static_dynamic_and_huffman_coded_fields() {
        let limits = NetLimits::default();
        // RFC 7541 C.4.1 and C.3.1, the Huffman-coded and the plain form of one request.
        let huffman = b"\x82\x86\x84\x41\x8c\xf1\xe3\xc2\xe5\xf2\x3a\x6b\xa0\xab\x90\xf4\xff";
        let plain = b"\x82\x86\x84\x41\x0fwww.example.com";
        let request = [(":method", "GET"), (":scheme", "http"), (":path", "/"), (":authority", "www.example.com")]
            .map(|(k, v)| (CompactStr::from_static(k), CompactStr::from_static(v)));
        assert_eq!(read_fields(huffman, &limits).unwrap(), request);
        assert_eq!(read_fields(plain, &limits).unwrap(), request);
        // A table size of 200, then a field kept and referred to twice, whole and by name.
        let kept = b"\x3f\xa9\x01\x40\x01a\x01b\xbe\x7e\x01c\xbf";
        let expected = [("a", "b"), ("a", "b"), ("a", "c"), ("a", "b")].map(|(k, v)| (CompactStr::from_static(k), CompactStr::from_static(v)));
        assert_eq!(read_fields(kept, &limits).unwrap(), expected);
        for broken in [&b"\x80"[..], b"\xbe", b"\x40\x02a", b"\xff\xff\xff\xff\xff\xff"] {
            assert_eq!(read_fields(broken, &limits), None, "{broken:?}");
        }
        let long = "v".repeat(300);
        let block = write_fields(&[(":status", "200"), ("Set-Cookie", &long)]);
        assert_eq!(read_fields(&block, &limits).unwrap(), [(":status".into(), "200".into()), ("set-cookie".into(), long.into())]);
    }
}

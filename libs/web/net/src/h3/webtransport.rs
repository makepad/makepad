//! The ENABLE_WEBTRANSPORT / :protocol=webtransport draft wire profile.
use super::frame;
use crate::{
    quic::{
        invalid,
        wire::{put, varint},
        Connection, Result,
    },
    Headers,
};
pub const BIDI: u64 = 0x41;
pub const UNI: u64 = 0x54;
pub const CLOSE_SESSION: u64 = 0x2843;
pub fn connect_headers(authority: &str, path: &str, origin: &str) -> Headers {
    [
        (":method", "CONNECT"),
        (":protocol", "webtransport"),
        (":scheme", "https"),
        (":authority", authority),
        (":path", path),
        ("origin", origin),
    ]
    .iter()
    .map(|(n, v)| (n.to_string(), v.to_string()))
    .collect()
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    id: u64,
}
impl Session {
    pub(crate) fn new(id: u64) -> Result<Self> {
        if id & 3 != 0 {
            return Err(invalid("invalid WebTransport session ID"));
        }
        Ok(Self { id })
    }
    pub fn id(self) -> u64 {
        self.id
    }
    pub(crate) fn open(self, c: &mut Connection, uni: bool) -> Result<u64> {
        let mut prefix = Vec::new();
        put(&mut prefix, if uni { UNI } else { BIDI })?;
        put(&mut prefix, self.id)?;
        let id = c.open_stream(uni)?;
        c.send_stream(id, &prefix, false)?;
        Ok(id)
    }
    pub(crate) fn datagram(self, c: &mut Connection, data: &[u8]) -> Result<()> {
        let mut b = Vec::new();
        put(&mut b, self.id / 4)?;
        b.extend(data);
        c.send_datagram(&b)
    }
    pub(crate) fn close(self, c: &mut Connection, code: u32, reason: &str) -> Result<()> {
        if reason.len() > 1024 {
            return Err(invalid("WebTransport close reason too long"));
        }
        let mut b = code.to_be_bytes().to_vec();
        b.extend(reason.as_bytes());
        c.send_stream(self.id, &frame::encode(frame::DATA, &frame::encode(CLOSE_SESSION, &b)?)?, true)
    }
}
pub fn decode_datagram(mut b: &[u8]) -> Result<(u64, &[u8])> {
    let quarter = varint(&mut b)?;
    if quarter >= 1 << 60 {
        return Err(invalid("quarter stream ID overflow"));
    }
    Ok((quarter * 4, b))
}
pub(super) fn decode_close(b: &[u8]) -> Result<(u32, String)> {
    if !(4..=1028).contains(&b.len()) {
        return Err(invalid("invalid WebTransport close capsule"));
    }
    let reason =
        std::str::from_utf8(&b[4..]).map_err(|_| invalid("invalid WebTransport close reason"))?.to_owned();
    Ok((u32::from_be_bytes(b[..4].try_into().unwrap()), reason))
}

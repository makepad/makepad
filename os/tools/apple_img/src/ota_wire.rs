//! The authenticated TCP OTA wire between `apple-img net` and a running MakepadOS image's OTA
//! service (`os/relax_host/src/ota_net.rs` includes this file). The kernel's UDP rescue
//! responder on port 9000 is a separate protocol and stays as it is.
//!
//! The device opens every session with a [`Hello`]: a fresh 32-byte nonce, and whether it holds
//! an OTA key at all (without one it refuses every command and closes). Every frame after it,
//! both ways, is sealed with HMAC-SHA256 under the device's `/etc/ota.key` over a domain tag,
//! the session nonce, the frame header and its text. Requests count up from sequence 1, so a
//! sealed frame replays neither into another session (its nonce) nor within its own (its
//! sequence). A request names its payload's length and SHA-256; the payload follows only after
//! the device answered [`Status::Ready`], and the device keeps it only when its digest matches.
use makepad_os_core::{kdf::hmac_sha256, ota::Sha256};
use std::io::{self, Read, Write};

/// The device's TCP port, beside the kernel's UDP rescue port 9000.
pub const OTA_TCP_PORT: u16 = 9001;
/// The largest piece of a payload either side buffers (the store's staging chunk).
pub const CHUNK_MAX: usize = 2 << 20;
/// The largest frame text: an item name, a drain time, a refusal, or a status that lists every
/// staged item (a whole pool and its CodeDB: about 180 bytes an item). It holds the largest
/// apply record (`OTA_RECORD_MAX`) as JSON; a longer status lists fewer items.
pub const TEXT_MAX: usize = 2 << 20;
/// The item whose payload is a kernel image for the inactive A/B slot.
pub const KERNEL_ITEM: &str = "kernel";
/// [`Frame::flags`] of an apply: go ahead even while leases still run.
pub const FLAG_FORCE: u8 = 1;
/// [`Frame::flags`] of an apply: keep the source edits under `/overlay/` over the new base.
pub const FLAG_KEEP_OVERLAY: u8 = 2;
/// [`Frame::flags`] of an apply: delete the source edits under `/overlay/` with the update.
pub const FLAG_DISCARD_OVERLAY: u8 = 4;

const HELLO_MAGIC: &[u8; 8] = b"MKPOTAH1";
const FRAME_MAGIC: &[u8; 8] = b"MKPOTAF1";
const MAC_DOMAIN: &[u8] = b"MKP-OTA-TCP-V1";
const HELLO_LEN: usize = 48;
const HEADER_LEN: usize = 64;
const HELLO_KEYED: u32 = 1;

#[derive(Debug)]
pub enum WireError {
    Io(io::Error),
    Malformed(&'static str),
    /// The frame's seal does not match this key and session.
    BadMac,
}

impl From<io::Error> for WireError {
    fn from(e: io::Error) -> Self { Self::Io(e) }
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Malformed(why) => write!(f, "malformed OTA frame: {why}"),
            Self::BadMac => f.write_str("the frame is not sealed with this OTA key and session"),
        }
    }
}

/// The device's first bytes of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hello {
    pub nonce: [u8; 32],
    /// The device holds an OTA key; without one it accepts nothing.
    pub keyed: bool,
}

impl Hello {
    pub fn write(&self, w: &mut impl Write) -> io::Result<()> {
        let mut b = [0; HELLO_LEN];
        b[..8].copy_from_slice(HELLO_MAGIC);
        b[8..12].copy_from_slice(&(if self.keyed { HELLO_KEYED } else { 0 }).to_le_bytes());
        b[12..16].copy_from_slice(&(CHUNK_MAX as u32).to_le_bytes());
        b[16..].copy_from_slice(&self.nonce);
        w.write_all(&b)?;
        w.flush()
    }

    pub fn read(r: &mut impl Read) -> Result<Self, WireError> {
        let mut b = [0; HELLO_LEN];
        r.read_exact(&mut b)?;
        if &b[..8] != HELLO_MAGIC { return Err(WireError::Malformed("not an OTA service")); }
        let flags = u32::from_le_bytes(b[8..12].try_into().unwrap());
        Ok(Self { keyed: flags & HELLO_KEYED != 0, nonce: b[16..].try_into().unwrap() })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Verb {
    /// Report revisions, slots, leases, store space and what is staged.
    Status = 1,
    /// Take one item's payload into the staging area (or a kernel into the inactive slot).
    Stage = 2,
    /// Drain the leases, record the staged update for commit and restart into it.
    Apply = 3,
    /// Drop everything staged in the store.
    Discard = 4,
}

impl Verb {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Status,
            2 => Self::Stage,
            3 => Self::Apply,
            4 => Self::Discard,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    /// A request, or a response that did what was asked.
    Ok = 0,
    /// Send the payload now.
    Ready = 1,
    /// The request's seal did not match: the session ends.
    BadMac = 2,
    BadRequest = 3,
    /// The payload's SHA-256 is not the one the request named; nothing was kept.
    BadDigest = 4,
    /// Leases still run: the text says how many.
    Busy = 5,
    /// Not allowed: a preserved or unknown item, nothing staged, or an update under way.
    Refused = 6,
    /// The device could not do it; the text says why.
    Failed = 7,
    TooLarge = 8,
}

impl Status {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Ok,
            1 => Self::Ready,
            2 => Self::BadMac,
            3 => Self::BadRequest,
            4 => Self::BadDigest,
            5 => Self::Busy,
            6 => Self::Refused,
            7 => Self::Failed,
            8 => Self::TooLarge,
            _ => return None,
        })
    }
}

/// One sealed message: a request (`response == false`) or the device's answer to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub response: bool,
    pub verb: Verb,
    pub status: Status,
    pub flags: u8,
    pub seq: u64,
    /// Bytes of payload that follow a request once the device answered `Ready`.
    pub payload_len: u64,
    pub payload_sha256: [u8; 32],
    pub text: String,
}

impl Frame {
    pub fn request(verb: Verb, seq: u64, flags: u8, text: &str) -> Self {
        Self { response: false, verb, status: Status::Ok, flags, seq, payload_len: 0, payload_sha256: [0; 32], text: text.into() }
    }

    pub fn with_payload(mut self, len: u64, sha256: [u8; 32]) -> Self {
        self.payload_len = len;
        self.payload_sha256 = sha256;
        self
    }

    /// The answer to `request`, which echoes its verb and sequence.
    pub fn answer(request: &Frame, status: Status, text: &str) -> Self {
        Self { response: true, verb: request.verb, status, flags: 0, seq: request.seq, payload_len: 0, payload_sha256: [0; 32], text: text.into() }
    }

    fn header(&self) -> [u8; HEADER_LEN] {
        let mut h = [0; HEADER_LEN];
        h[..8].copy_from_slice(FRAME_MAGIC);
        h[8] = if self.response { b'R' } else { b'Q' };
        h[9] = self.verb as u8;
        h[10] = self.status as u8;
        h[11] = self.flags;
        h[12..16].copy_from_slice(&(self.text.len() as u32).to_le_bytes());
        h[16..24].copy_from_slice(&self.seq.to_le_bytes());
        h[24..32].copy_from_slice(&self.payload_len.to_le_bytes());
        h[32..].copy_from_slice(&self.payload_sha256);
        h
    }

    pub fn write_sealed(&self, w: &mut impl Write, key: &[u8; 32], nonce: &[u8; 32]) -> io::Result<()> {
        if self.text.len() > TEXT_MAX { return Err(io::Error::new(io::ErrorKind::InvalidInput, "OTA frame text too long")); }
        let header = self.header();
        let mac = seal(key, nonce, &header, self.text.as_bytes());
        let mut wire = Vec::with_capacity(HEADER_LEN + self.text.len() + 32);
        wire.extend_from_slice(&header);
        wire.extend_from_slice(self.text.as_bytes());
        wire.extend_from_slice(&mac);
        w.write_all(&wire)?;
        w.flush()
    }

    /// The next sealed frame, or `Ok(None)` when the peer closed between frames.
    pub fn read_sealed(r: &mut impl Read, key: &[u8; 32], nonce: &[u8; 32]) -> Result<Option<Self>, WireError> {
        let mut header = [0; HEADER_LEN];
        let mut got = 0;
        while got < HEADER_LEN {
            match r.read(&mut header[got..]) {
                Ok(0) if got == 0 => return Ok(None),
                Ok(0) => return Err(WireError::Io(io::ErrorKind::UnexpectedEof.into())),
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        if &header[..8] != FRAME_MAGIC { return Err(WireError::Malformed("bad magic")); }
        let text_len = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
        if text_len > TEXT_MAX { return Err(WireError::Malformed("text too long")); }
        let mut rest = vec![0; text_len + 32];
        r.read_exact(&mut rest)?;
        let (text, mac) = rest.split_at(text_len);
        if !same(&seal(key, nonce, &header, text), mac.try_into().unwrap()) { return Err(WireError::BadMac); }
        let response = match header[8] {
            b'Q' => false,
            b'R' => true,
            _ => return Err(WireError::Malformed("bad direction")),
        };
        Ok(Some(Self {
            response,
            verb: Verb::from_u8(header[9]).ok_or(WireError::Malformed("unknown verb"))?,
            status: Status::from_u8(header[10]).ok_or(WireError::Malformed("unknown status"))?,
            flags: header[11],
            seq: u64::from_le_bytes(header[16..24].try_into().unwrap()),
            payload_len: u64::from_le_bytes(header[24..32].try_into().unwrap()),
            payload_sha256: header[32..].try_into().unwrap(),
            text: String::from_utf8(text.to_vec()).map_err(|_| WireError::Malformed("text is not UTF-8"))?,
        }))
    }
}

fn seal(key: &[u8; 32], nonce: &[u8; 32], header: &[u8; HEADER_LEN], text: &[u8]) -> [u8; 32] {
    hmac_sha256(key, &[MAC_DOMAIN, nonce, header, text].concat())
}

/// Compares every byte, so the time taken says nothing about where a forged seal differs.
fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let difference = a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y));
    core::hint::black_box(difference) == 0
}

/// SHA-256 of everything `read` yields, a [`CHUNK_MAX`] at most at a time, and its length.
pub fn digest_stream(read: &mut impl Read) -> io::Result<([u8; 32], u64)> {
    let mut sha = Sha256::new();
    let mut buf = vec![0; CHUNK_MAX.min(1 << 20)];
    let mut len = 0u64;
    loop {
        match read.read(&mut buf) {
            Ok(0) => return Ok((sha.finalize(), len)),
            Ok(n) => {
                sha.update(&buf[..n]);
                len += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Lowercase hexadecimal, as status texts and records print digests.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const NONCE: [u8; 32] = [9; 32];

    #[test]
    fn sealed_frames_round_trip_and_bind_key_session_and_every_header_byte() {
        let request = Frame::request(Verb::Stage, 3, 0, "pack/base").with_payload(1 << 30, [5; 32]);
        let mut wire = Vec::new();
        request.write_sealed(&mut wire, &KEY, &NONCE).unwrap();
        assert_eq!(Frame::read_sealed(&mut wire.as_slice(), &KEY, &NONCE).unwrap(), Some(request.clone()));
        assert!(matches!(Frame::read_sealed(&mut wire.as_slice(), &[8; 32], &NONCE), Err(WireError::BadMac)));
        assert!(matches!(Frame::read_sealed(&mut wire.as_slice(), &KEY, &[1; 32]), Err(WireError::BadMac)), "another session");
        for i in 8..wire.len() {
            let mut forged = wire.clone();
            forged[i] ^= 1;
            assert!(Frame::read_sealed(&mut forged.as_slice(), &KEY, &NONCE).is_err(), "byte {i} is not sealed");
        }
        let answer = Frame::answer(&request, Status::Ready, "");
        assert_eq!((answer.response, answer.verb, answer.seq, answer.payload_len), (true, Verb::Stage, 3, 0));
        assert_eq!(Frame::read_sealed(&mut io::empty(), &KEY, &NONCE).unwrap(), None, "a close between frames");
        assert!(Frame::read_sealed(&mut &wire[..10], &KEY, &NONCE).is_err(), "a close inside one");
    }

    #[test]
    fn a_status_of_a_whole_pool_fits_one_frame_and_a_longer_text_never_leaves() {
        let listing = "x".repeat(TEXT_MAX);
        let status = Frame::answer(&Frame::request(Verb::Status, 1, 0, ""), Status::Ok, &listing);
        let mut wire = Vec::new();
        status.write_sealed(&mut wire, &KEY, &NONCE).unwrap();
        assert_eq!(Frame::read_sealed(&mut wire.as_slice(), &KEY, &NONCE).unwrap(), Some(status));
        let longer = Frame::answer(&Frame::request(Verb::Status, 1, 0, ""), Status::Ok, &format!("{listing}x"));
        assert!(longer.write_sealed(&mut Vec::new(), &KEY, &NONCE).is_err());
        // A header that claims more is refused before its text is read.
        wire[12..16].copy_from_slice(&(TEXT_MAX as u32 + 1).to_le_bytes());
        assert!(matches!(Frame::read_sealed(&mut wire.as_slice(), &KEY, &NONCE), Err(WireError::Malformed("text too long"))));
    }

    #[test]
    fn hello_carries_the_nonce_and_whether_the_device_is_keyed() {
        for keyed in [false, true] {
            let mut wire = Vec::new();
            Hello { nonce: NONCE, keyed }.write(&mut wire).unwrap();
            assert_eq!(Hello::read(&mut wire.as_slice()).unwrap(), Hello { nonce: NONCE, keyed });
        }
        assert!(Hello::read(&mut [0u8; HELLO_LEN].as_slice()).is_err());
    }

    #[test]
    fn digest_stream_matches_the_one_shot_digest() {
        let data: Vec<u8> = (0..3 * (1 << 20) + 17).map(|i| (i * 31) as u8).collect();
        assert_eq!(digest_stream(&mut data.as_slice()).unwrap(), (Sha256::digest(&data), data.len() as u64));
        assert_eq!(hex(&[0, 0xab, 0x10]), "00ab10");
    }
}

//! A single-use link to this app: the secret in it, the keys that follow from the secret, and
//! the text a QR code holds.
//!
//! The code sits in the address's fragment, which a browser never sends anywhere: only the
//! device that opens the link and the host know it.

use makepad_network::{p2p::seal::hkdf_sha256, tls::{os_random, to_hex}};
use std::{io, net::{Ipv4Addr, SocketAddrV4}};

const HAS_LAN: u8 = 1;
const KNOCK: u8 = 2;
const PUBLIC_LEN: usize = 56;
const WITH_LAN_LEN: usize = PUBLIC_LEN + 6;
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// The words that keep one product's links, proofs and signatures apart from another's. Both
/// ends must hold the same ones.
#[derive(Clone, Copy, Debug)]
pub struct Labels {
    /// Byte 0 of a link's code.
    pub version: u8,
    /// The HKDF salt of everything that follows from a link's secret.
    pub invite: &'static [u8],
    pub query: &'static [u8],
    pub transcript: &'static [u8],
    pub traffic: &'static [u8],
    pub signature: &'static [u8],
}

/// The labels of this crate's own page (`web/link.js`).
pub const REMOTE_LABELS: Labels = Labels {
    version: 3, invite: b"makepad wasm remote invite v1", query: b"makepad wasm remote query", transcript: b"makepad wasm remote v1\0",
    traffic: b"makepad wasm remote v1 keys\0", signature: b"makepad wasm remote v1 proof\0",
};

pub struct Invite { secret: [u8; 16] }

#[derive(Debug, PartialEq, Eq)]
pub struct Hint {
    pub public: SocketAddrV4,
    pub lan: Option<SocketAddrV4>,
    pub knock: bool,
    pub fingerprint: [u8; 32],
}

pub struct Derived {
    pub gate: [u8; 32],
    pub ice_ufrag: String,
    pub ice_pwd: String,
    pub knock_slot: [u8; 16],
    pub knock_key: [u8; 16],
}

/// Erases a secret in a way the compiler keeps.
pub fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: the byte is live and exclusively borrowed. Keep the erase on drop.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

impl Drop for Invite {
    fn drop(&mut self) { wipe(&mut self.secret); }
}

impl Drop for Derived {
    fn drop(&mut self) {
        wipe(&mut self.gate);
        wipe(&mut self.knock_slot);
        wipe(&mut self.knock_key);
        wipe(&mut std::mem::take(&mut self.ice_ufrag).into_bytes());
        wipe(&mut std::mem::take(&mut self.ice_pwd).into_bytes());
    }
}

// The raw code also holds the secret, including on a failed parse.
struct WireBytes([u8; WITH_LAN_LEN]);

impl Drop for WireBytes {
    fn drop(&mut self) { wipe(&mut self.0); }
}

impl Invite {
    pub fn random() -> io::Result<Self> {
        let mut invite = Self { secret: [0; 16] };
        os_random(&mut invite.secret)?;
        Ok(invite)
    }

    pub fn new(secret: [u8; 16]) -> Self { Self { secret } }

    pub fn secret(&self) -> &[u8; 16] { &self.secret }

    pub fn derive(&self, labels: &Labels) -> Derived {
        let mut derived = Derived { gate: [0; 32], ice_ufrag: String::new(), ice_pwd: String::new(), knock_slot: [0; 16], knock_key: [0; 16] };
        let (mut ufrag, mut pwd) = ([0; 8], [0; 16]);
        let derive = |info: &[u8], out: &mut [u8]| hkdf_sha256(labels.invite, &self.secret, info, out);
        derive(b"gate", &mut derived.gate);
        derive(b"ice ufrag", &mut ufrag);
        derive(b"ice pwd", &mut pwd);
        derive(b"knock slot", &mut derived.knock_slot);
        derive(b"knock key", &mut derived.knock_key);
        derived.ice_ufrag = to_hex(&ufrag);
        derived.ice_pwd = to_hex(&pwd);
        wipe(&mut ufrag);
        wipe(&mut pwd);
        derived
    }

    /// Version, flags, secret, addresses and certificate fingerprint, in unpadded base64url.
    pub fn code(&self, labels: &Labels, hint: &Hint) -> String { self.code_flagged(labels, 0, hint) }

    /// The same code with flag bits of the product's own; bits 0 and 1 are the layout's.
    pub fn code_flagged(&self, labels: &Labels, flags: u8, hint: &Hint) -> String {
        assert_eq!(flags & (HAS_LAN | KNOCK), 0, "the layout's own flags");
        fn write_addr(out: &mut [u8], addr: SocketAddrV4) {
            out[..4].copy_from_slice(&addr.ip().octets());
            out[4..].copy_from_slice(&addr.port().to_be_bytes());
        }
        let mut raw = WireBytes([0; WITH_LAN_LEN]);
        let bytes = &mut raw.0;
        bytes[0] = labels.version;
        bytes[1] = if hint.lan.is_some() { HAS_LAN } else { 0 } | if hint.knock { KNOCK } else { 0 } | flags;
        bytes[2..18].copy_from_slice(&self.secret);
        write_addr(&mut bytes[18..24], hint.public);
        let len = if let Some(lan) = hint.lan {
            write_addr(&mut bytes[24..30], lan);
            WITH_LAN_LEN
        } else {
            PUBLIC_LEN
        };
        bytes[len - 32..len].copy_from_slice(&hint.fingerprint);
        base64url(&bytes[..len])
    }

    pub fn link(&self, labels: &Labels, page: &str, hint: &Hint) -> String { link_text(labels, page, &self.code(labels, hint)) }
}

/// The text of the QR code: the page's address, a query of its own, `#`, and the code. A
/// browser that already shows the page would take a new fragment alone without loading
/// anything, so each code gets its own address: four characters derived one way from it. The
/// query reaches the page's server; the code does not.
pub fn link_text(labels: &Labels, page: &str, code: &str) -> String {
    let mut query = [0; 3];
    hkdf_sha256(&[], code.as_bytes(), labels.query, &mut query);
    format!("{page}?{}#{code}", base64url(&query))
}

/// Accepts the bare code, a fragment beginning with `#`, or a URL containing the code.
pub fn parse_code(labels: &Labels, text: &str) -> Option<(Invite, Hint)> {
    parse_code_flagged(labels, 0, text).map(|(invite, hint, _)| (invite, hint))
}

/// Like [`parse_code`], for codes that may carry the product's own flag bits in `allowed`; also
/// gives the ones that were set.
pub fn parse_code_flagged(labels: &Labels, allowed: u8, text: &str) -> Option<(Invite, Hint, u8)> {
    fn read_addr(bytes: &[u8]) -> Option<SocketAddrV4> {
        let &[a, b, c, d, hi, lo] = bytes else { return None };
        let port = u16::from_be_bytes([hi, lo]);
        (port != 0).then(|| SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port))
    }
    let code = text.rsplit('#').next()?;
    let len = match code.len() {
        75 => PUBLIC_LEN,
        83 => WITH_LAN_LEN,
        _ => return None,
    };
    let mut raw = WireBytes([0; WITH_LAN_LEN]);
    let bytes = &mut raw.0[..len];
    decode_base64url(code, bytes)?;
    if bytes[0] != labels.version { return None }
    let lan = match (bytes[1] & !(KNOCK | allowed), len) {
        (0, PUBLIC_LEN) => None,
        (HAS_LAN, WITH_LAN_LEN) => Some(read_addr(&bytes[24..30])?),
        _ => return None,
    };
    let hint = Hint { public: read_addr(&bytes[18..24])?, lan, knock: bytes[1] & KNOCK != 0, fingerprint: bytes[len - 32..].try_into().ok()? };
    Some((Invite::new(bytes[2..18].try_into().ok()?), hint, bytes[1] & allowed))
}

/// Unpadded base64url.
pub fn base64url(bytes: &[u8]) -> String {
    let mut code = String::with_capacity((bytes.len() * 8).div_ceil(6));
    let mut pending = 0u16;
    let mut bits = 0;
    for &byte in bytes {
        pending = pending << 8 | u16::from(byte);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            code.push(ALPHABET[((pending >> bits) & 63) as usize] as char);
        }
    }
    if bits != 0 {
        code.push(ALPHABET[((pending << (6 - bits)) & 63) as usize] as char);
    }
    code
}

/// Fills `bytes` from a canonical encoding of exactly that length.
pub fn decode_base64url(code: &str, bytes: &mut [u8]) -> Option<()> {
    let mut out = bytes.iter_mut();
    let mut pending = 0u16;
    let mut bits = 0;
    for c in code.bytes() {
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        pending = pending << 6 | u16::from(digit);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            *out.next()? = (pending >> bits) as u8;
        }
    }
    // The unused bits of the last digit must be zero for a canonical encoding.
    (out.next().is_none() && pending & ((1 << bits) - 1) == 0).then_some(())
}

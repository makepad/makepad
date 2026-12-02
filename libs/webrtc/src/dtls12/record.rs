use super::Secret;
use makepad_network::p2p::{gcm::Gcm128, seal::ReplayWindow};
use std::{borrow::Cow, io};

pub(super) const HEADER: usize = 13;
pub(super) const OVERHEAD: usize = 24;
pub(super) const VERSION: u16 = 0xfefd;
pub(super) const CCS: u8 = 20;
pub(super) const ALERT: u8 = 21;
pub(super) const HANDSHAKE: u8 = 22;
pub(super) const APPLICATION: u8 = 23;
const MAX_PLAINTEXT: usize = 1 << 14;
const SEQ_MASK: u64 = (1 << 48) - 1;

pub(super) struct Wire<'a> {
    pub kind: u8,
    pub epoch: u16,
    version: u16,
    seq: u64,
    body: &'a [u8],
}

impl<'a> Wire<'a> {
    // A truncated record (including a missing explicit nonce/tag) has no
    // usable boundary. The caller discards the remainder of this datagram.
    pub fn take(datagram: &mut &'a [u8]) -> Option<Self> {
        let header = datagram.get(..HEADER)?;
        let number = u64::from_be_bytes(header[3..11].try_into().unwrap());
        let epoch = (number >> 48) as u16;
        let len = u16::from_be_bytes([header[11], header[12]]) as usize;
        if epoch == 1 && len < OVERHEAD {
            return None;
        }
        let body = datagram.get(HEADER..HEADER + len)?;
        *datagram = &datagram[HEADER + len..];
        Some(Self {
            kind: header[0],
            version: u16::from_be_bytes([header[1], header[2]]),
            epoch,
            seq: number & SEQ_MASK,
            body,
        })
    }
}

struct Cipher {
    gcm: Gcm128,
    iv: [u8; 4],
}

impl Cipher {
    fn nonce(&self, explicit: &[u8]) -> [u8; 12] {
        let mut nonce = [0; 12];
        nonce[..4].copy_from_slice(&self.iv);
        nonce[4..].copy_from_slice(explicit);
        nonce
    }
}

fn aad(number: &[u8; 8], kind: u8, len: usize) -> [u8; 13] {
    let mut bytes = [0; 13];
    bytes[..8].copy_from_slice(number);
    bytes[8] = kind;
    bytes[9..11].copy_from_slice(&VERSION.to_be_bytes());
    bytes[11..].copy_from_slice(&(len as u16).to_be_bytes());
    bytes
}

pub(super) struct Records {
    tx_seq: [u64; 2],
    window: [ReplayWindow; 2],
    tx: Option<Cipher>,
    rx: Option<Cipher>,
    pub read_epoch: u16,
}

impl Records {
    pub fn new() -> Self {
        Self {
            tx_seq: [0; 2],
            window: [ReplayWindow::new(64), ReplayWindow::new(64)],
            tx: None,
            rx: None,
            read_epoch: 0,
        }
    }

    pub fn install(&mut self, block: &Secret<40>, server: bool) -> io::Result<()> {
        let cipher = |key: &[u8], iv: &[u8]| -> io::Result<Cipher> {
            Ok(Cipher { gcm: Gcm128::new(key.try_into().unwrap())?, iv: iv.try_into().unwrap() })
        };
        let client = cipher(&block.0[..16], &block.0[32..36])?;
        let home = cipher(&block.0[16..32], &block.0[36..])?;
        let (tx, rx) = if server { (home, client) } else { (client, home) };
        self.tx = Some(tx);
        self.rx = Some(rx);
        Ok(())
    }

    pub fn open<'a>(&mut self, wire: &Wire<'a>) -> Option<Cow<'a, [u8]>> {
        if !matches!(wire.kind, CCS | ALERT | HANDSHAKE | APPLICATION) || wire.epoch > self.read_epoch {
            return None;
        }
        let window = &mut self.window[wire.epoch as usize];
        if !window.check(wire.seq) {
            return None;
        }
        let plain = if wire.epoch == 0 {
            if !matches!(wire.version, 0xfeff | VERSION)
                || wire.body.len() > MAX_PLAINTEXT
                || wire.kind == APPLICATION
                || (self.read_epoch == 1 && wire.kind != HANDSHAKE)
            {
                return None;
            }
            Cow::Borrowed(wire.body)
        } else {
            let len = wire.body.len().checked_sub(OVERHEAD)?;
            if wire.version != VERSION || len > MAX_PLAINTEXT {
                return None;
            }
            let cipher = self.rx.as_mut()?;
            let number = ((1u64 << 48) | wire.seq).to_be_bytes();
            let nonce = cipher.nonce(&wire.body[..8]);
            Cow::Owned(cipher.gcm.open(&nonce, &aad(&number, wire.kind, len), &wire.body[8..])?)
        };
        window.commit(wire.seq);
        Some(plain)
    }

    pub fn encode(&mut self, epoch: u16, kind: u8, plain: &[u8]) -> io::Result<Vec<u8>> {
        let seq = &mut self.tx_seq[epoch as usize];
        if *seq >= SEQ_MASK {
            return Err(io::Error::other("DTLS sequence exhausted"));
        }
        let len = plain.len() + if epoch == 1 { OVERHEAD } else { 0 };
        let wire_len = u16::try_from(len).map_err(|_| io::ErrorKind::InvalidInput)?;
        let number = ((u64::from(epoch) << 48) | *seq).to_be_bytes();
        *seq += 1;
        let mut out = Vec::with_capacity(HEADER + len);
        out.push(kind);
        out.extend_from_slice(&VERSION.to_be_bytes());
        out.extend_from_slice(&number);
        out.extend_from_slice(&wire_len.to_be_bytes());
        if epoch == 1 {
            let cipher = self.tx.as_mut().ok_or(io::ErrorKind::InvalidInput)?;
            out.extend_from_slice(&number);
            let nonce = cipher.nonce(&number);
            out.extend(cipher.gcm.seal(&nonce, &aad(&number, kind, plain.len()), plain)?);
        } else {
            out.extend_from_slice(plain);
        }
        Ok(out)
    }
}

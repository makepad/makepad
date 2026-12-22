//! The hybrid proof between a browser and its host, and the sealed messages after it, on the
//! ordered data channel.
//!
//! The link's secret opens the gate; then both ends sign the transcript, which holds the
//! certificate the browser was told to expect, and agree on keys by P-256 and ML-KEM-768.

use crate::invite::{wipe, Labels};
use makepad_network::{
    digest::Sha256,
    mlkem::mlkem768::{self, Ciphertext, DecapsulationKey, SharedSecret},
    p2p::{gcm::Gcm256, seal::{hkdf_sha256, hmac_sha256_parts}},
    tls::{self, constant_time_eq},
};
use std::{cell::Cell, io, sync::Arc};

/// An uncompressed P-256 point.
pub type PublicKey = [u8; 65];

/// What signs an end's proofs. A product whose device key also signs other things implements it
/// on that key, so the private half never leaves it.
pub trait Signer: Send + Sync {
    fn public(&self) -> PublicKey;
    /// A DER ECDSA-SHA256 signature over `label` followed by `transcript`.
    fn sign(&self, label: &'static [u8], transcript: &[u8; 32]) -> io::Result<Vec<u8>>;
}

/// A P-256 key that signs proofs.
pub struct DeviceKey { private: Secret<{ tls::X963_KEY_LEN }> }

impl DeviceKey {
    pub fn generate() -> io::Result<Self> { Ok(Self { private: Secret(tls::generate_p256()?) }) }
    pub fn public(&self) -> PublicKey { self.private.0[..65].try_into().unwrap() }
}

impl Signer for DeviceKey {
    fn public(&self) -> PublicKey { DeviceKey::public(self) }
    fn sign(&self, label: &'static [u8], transcript: &[u8; 32]) -> io::Result<Vec<u8>> {
        tls::sign_p256_sha256(&self.private.0, &[label, transcript].concat())
    }
}

pub const PROOF_VERSION: u16 = 2;
pub const PART: usize = 16_000;
pub const MORE: u8 = 1;
const VERSION: [u8; 2] = PROOF_VERSION.to_be_bytes();
const FRAME_HEADER: usize = 6;
const TAG: usize = 16;
const BAD_CRYPTO: &str = "proof refused: bad signature or kem";

struct Secret<const N: usize>([u8; N]);

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) { wipe(&mut self.0) }
}

/// What a proof is for: a byte of the product's own, which enters the transcript so that one
/// kind of proof never passes as another; the gate; and the one device it is pinned to, if any.
pub struct Mode {
    pub byte: u8,
    pub gate: [u8; 32],
    pub device: Option<PublicKey>,
}

impl Mode {
    fn t0(&self, labels: &Labels, fingerprint: &[u8; 32]) -> [u8; 32] { hash(&[labels.transcript, &[self.byte], fingerprint]) }
}

impl Drop for Mode {
    fn drop(&mut self) { wipe(&mut self.gate); }
}

/// Local verdict only. A refusal carries no data-channel reply.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal;

fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts { hash.update(part) }
    hash.finalise()
}

fn mac(gate: &[u8; 32], parts: &[&[u8]]) -> [u8; 16] {
    hmac_sha256_parts(gate, parts)[..16].try_into().unwrap()
}

fn sign(labels: &Labels, key: &dyn Signer, transcript: &[u8; 32]) -> Result<[u8; 64], Refusal> {
    let der = key.sign(labels.signature, transcript).map_err(|_| Refusal)?;
    tls::ecdsa_raw_from_der(&der).ok_or(Refusal)
}

fn verify(labels: &Labels, public: &PublicKey, transcript: &[u8; 32], raw: &[u8]) -> Result<(), Refusal> {
    let der = tls::x509::ecdsa_sig_from_raw(raw);
    tls::verify_p256_sha256(public, &[labels.signature, transcript].concat(), &der).then_some(()).ok_or(Refusal)
}

fn traffic_keys(labels: &Labels, shared: Secret<32>, pq: SharedSecret, t2: &[u8; 32]) -> Secret<64> {
    let mut ikm = Secret([0; 64]);
    ikm.0[..32].copy_from_slice(&shared.0);
    ikm.0[32..].copy_from_slice(pq.as_bytes());
    let mut okm = Secret([0; 64]);
    hkdf_sha256(&[], &ikm.0, &[labels.traffic, t2].concat(), &mut okm.0);
    okm
}

pub struct Linked {
    pub device: PublicKey,
    pub label: String,
    // Take the two keyed ciphers once. A second Frames for the same proof would reuse nonce zero.
    ciphers: Cell<Option<(Gcm256, Gcm256)>>,
}

impl Linked {
    fn new(device: PublicKey, label: &str, okm: Secret<64>) -> Result<Self, Refusal> {
        let b2h = Gcm256::new(okm.0[..32].try_into().unwrap()).map_err(|_| Refusal)?;
        let h2b = Gcm256::new(okm.0[32..].try_into().unwrap()).map_err(|_| Refusal)?;
        Ok(Self { device, label: label.into(), ciphers: Cell::new(Some((b2h, h2b))) })
    }
}

enum HostStep {
    Gate,
    Proof { t1: [u8; 32], dk: DecapsulationKey },
    Linked(Linked),
    End,
}

pub struct HostProof {
    labels: &'static Labels,
    key: Arc<dyn Signer>,
    mode: Mode,
    t0: [u8; 32],
    nonce: [u8; 16],
    eph: Secret<97>,
    step: HostStep,
    #[cfg(any(test, feature = "test-hooks"))]
    kem_seed: Option<Secret<64>>,
}

impl HostProof {
    pub fn new(labels: &'static Labels, key: Arc<dyn Signer>, mode: Mode, fingerprint: [u8; 32]) -> io::Result<Self> {
        let mut nonce = [0; 16];
        tls::os_random(&mut nonce)?;
        Ok(Self { labels, key, t0: mode.t0(labels, &fingerprint), mode, nonce, eph: Secret(tls::generate_p256()?), step: HostStep::Gate,
            #[cfg(any(test, feature = "test-hooks"))] kem_seed: None })
    }

    /// A proof with nothing random in it but its signature, for a product's wire vectors.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn fixed(labels: &'static Labels, key: Arc<dyn Signer>, mode: Mode, fingerprint: [u8; 32], nonce: [u8; 16],
                 eph: [u8; 97], kem_seed: [u8; 64]) -> Self {
        Self { labels, key, t0: mode.t0(labels, &fingerprint), mode, nonce, eph: Secret(eph), step: HostStep::Gate, kem_seed: Some(Secret(kem_seed)) }
    }

    /// Takes one message of the browser's and gives the reply, if there is one. The reason of a
    /// refusal is for this side's log: nothing of it goes on the wire.
    pub fn receive(&mut self, message: &[u8]) -> Result<Option<Vec<u8>>, &'static str> { self.receive_checking(message, |_| false) }

    /// Like [`receive`](Self::receive), for a host that remembers devices: a proof that is not
    /// pinned to one takes only a device that is not `known`, asked when the proof arrives.
    pub fn receive_checking(&mut self, message: &[u8], known: impl FnOnce(&PublicKey) -> bool) -> Result<Option<Vec<u8>>, &'static str> {
        match std::mem::replace(&mut self.step, HostStep::End) {
            HostStep::Gate => self.gate(message).map(Some),
            HostStep::Proof { t1, dk } => {
                const BAD_MSG3: &str = "proof refused: bad msg3 format";
                if message.len() < 1284 || message[0] != 3 { return Err(BAD_MSG3) }
                let len = usize::from(message[1283]);
                if len > 64 || message.len() != 1284 + len { return Err(BAD_MSG3) }
                let label = std::str::from_utf8(&message[1284..]).map_err(|_| BAD_MSG3)?;
                let eph: &PublicKey = message[1..66].try_into().unwrap();
                let device: &PublicKey = message[66..131].try_into().unwrap();
                let admitted = match &self.mode.device {
                    Some(pin) => constant_time_eq(pin, device),
                    None => *device != self.key.public() && !known(device),
                };
                if !admitted { return Err("proof refused: device not admitted") }
                let ct = Ciphertext::from_bytes(&message[131..1219]).map_err(|_| BAD_CRYPTO)?;
                let t2 = hash(&[&t1, eph, ct.as_bytes(), device, &message[1283..]]);
                verify(self.labels, device, &t2, &message[1219..1283]).map_err(|_| BAD_CRYPTO)?;
                let shared = Secret(tls::ecdh_p256(&self.eph.0, eph).map_err(|_| BAD_CRYPTO)?);
                let pq = mlkem768::decaps(&dk, &ct);
                drop(dk);
                let okm = traffic_keys(self.labels, shared, pq, &t2);
                self.step = HostStep::Linked(Linked::new(*device, label, okm).map_err(|_| BAD_CRYPTO)?);
                Ok(None)
            }
            _ => Err("proof refused: proof already ended"),
        }
    }

    fn gate(&mut self, message: &[u8]) -> Result<Vec<u8>, &'static str> {
        const BAD_GATE: &str = "proof refused: bad gate format";
        let [1, count @ 1..=8, ..] = message else { return Err(BAD_GATE) };
        let end = 2 + usize::from(*count) * 2;
        if message.len() != end + 32 { return Err(BAD_GATE) }
        let (g, mac_b) = message.split_at(end + 16);
        if !constant_time_eq(mac_b, &mac(&self.mode.gate, &[b"b", &self.t0, g])) { return Err("proof refused: gate mac mismatch") }
        if !g[2..end].chunks_exact(2).any(|v| v == VERSION) {
            // The caller sends this reply and closes. The proof is already terminal.
            return Ok([&[4, 1][..], &VERSION].concat());
        }
        let (ek, dk) = self.kem_keypair().map_err(|_| BAD_CRYPTO)?;
        let mac_h = mac(&self.mode.gate, &[b"h", &self.t0, g, &VERSION, &self.nonce]);
        let eph = &self.eph.0[..65];
        let public = self.key.public();
        let t1 = hash(&[&self.t0, g, &VERSION, &self.nonce, eph, &public, ek.as_bytes()]);
        let sig = sign(self.labels, &*self.key, &t1).map_err(|_| BAD_CRYPTO)?;
        self.step = HostStep::Proof { t1, dk };
        Ok([&[2][..], &VERSION, &self.nonce, &mac_h, eph, &public, ek.as_bytes(), &sig].concat())
    }

    fn kem_keypair(&mut self) -> Result<(mlkem768::EncapsulationKey, DecapsulationKey), Refusal> {
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(seed) = self.kem_seed.take() {
            return Ok(mlkem768::keygen_from_seed(seed.0[..32].try_into().unwrap(), seed.0[32..].try_into().unwrap()));
        }
        mlkem768::keygen().map_err(|_| Refusal)
    }

    /// Takes a successful result exactly once. Polling before the proof preserves its state.
    pub fn done(&mut self) -> Option<Linked> {
        if !matches!(self.step, HostStep::Linked(_)) { return None }
        match std::mem::replace(&mut self.step, HostStep::End) {
            HostStep::Linked(linked) => Some(linked),
            _ => unreachable!(),
        }
    }
}

struct Direction {
    cipher: Gcm256,
    dir: u32,
    next: Option<u64>,
}

impl Direction {
    fn nonce(&mut self) -> Option<[u8; 12]> {
        let counter = self.next?;
        self.next = counter.checked_add(1);
        let mut nonce = [0; 12];
        nonce[..4].copy_from_slice(&self.dir.to_be_bytes());
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        Some(nonce)
    }
}

pub struct Frames {
    send: Direction,
    recv: Direction,
    max_joined: usize,
    partial: Option<(u8, u32, Vec<u8>)>,
    /// The counter of the live pieces' nonces, apart from the ordered ones' by its direction.
    live: u64,
    live_id: u32,
}

/// The bytes of a live message in one piece. A browser is told that 64 KiB is the most it gets.
const LIVE_PART: usize = 48_000;

impl Frames {
    pub fn new(linked: &Linked, host: bool, max_joined: usize) -> Self {
        let (b2h, h2b) = linked.ciphers.take().expect("one frame session per proof");
        Self::with_ciphers(b2h, h2b, host, max_joined)
    }

    /// Frames keyed by another handshake's two traffic keys: `b2h` seals what the host opens.
    pub fn from_keys(b2h: [u8; 32], h2b: [u8; 32], host: bool, max_joined: usize) -> Result<Self, Refusal> {
        let (b2h, h2b) = (Secret(b2h), Secret(h2b));
        let cipher = |key: &Secret<32>| Gcm256::new(&key.0).map_err(|_| Refusal);
        Ok(Self::with_ciphers(cipher(&b2h)?, cipher(&h2b)?, host, max_joined))
    }

    /// Whether this session still seals and opens: a refused frame or an exhausted counter ends it.
    pub fn is_open(&self) -> bool { self.send.next.is_some() && self.recv.next.is_some() }

    fn with_ciphers(b2h: Gcm256, h2b: Gcm256, host: bool, max_joined: usize) -> Self {
        let b2h = Direction { cipher: b2h, dir: 1, next: Some(0) };
        let h2b = Direction { cipher: h2b, dir: 2, next: Some(0) };
        let (send, recv) = if host { (h2b, b2h) } else { (b2h, h2b) };
        Self { send, recv, max_joined, partial: None, live: 0, live_id: 0 }
    }

    pub fn seal_part(&mut self, ty: u8, flags: u8, rid: u32, part: &[u8]) -> Vec<u8> {
        assert!(part.len() <= PART, "oversized outgoing frame part");
        let nonce = self.send.nonce().expect("frame session is closed or exhausted");
        let plain = [&[ty, flags][..], &rid.to_be_bytes(), part].concat();
        self.send.cipher.seal(&nonce, &[], &plain).expect("sealing a bounded frame")
    }

    /// The pieces of a live message, each to be sent as it is, in any order or not at all: its
    /// counter, then sealed the channel, the message's number, the piece's index and their count.
    pub fn seal_live(&mut self, channel: u8, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.live_id = self.live_id.wrapping_add(1);
        let count = bytes.len().div_ceil(LIVE_PART).max(1) as u16;
        (0..count).map(|index| {
            self.live = self.live.checked_add(1).expect("live pieces are numbered in 64 bits");
            let counter = self.live.to_be_bytes();
            let nonce: [u8; 12] = [&3u32.to_be_bytes()[..], &counter].concat().try_into().unwrap();
            let at = usize::from(index) * LIVE_PART;
            let part = &bytes[at..bytes.len().min(at + LIVE_PART)];
            let plain = [&[channel][..], &self.live_id.to_be_bytes(), &index.to_be_bytes(), &count.to_be_bytes(), part].concat();
            [&counter[..], &self.send.cipher.seal(&nonce, &[], &plain).expect("sealing a bounded piece")].concat()
        }).collect()
    }

    pub fn seal(&mut self, ty: u8, flags: u8, rid: u32, payload: &[u8]) -> Vec<Vec<u8>> {
        let flags = flags & !MORE;
        if payload.is_empty() { return vec![self.seal_part(ty, flags, rid, &[])] }
        let mut parts = payload.chunks(PART).peekable();
        let mut messages = Vec::with_capacity(parts.len());
        while let Some(part) = parts.next() {
            let flags = if parts.peek().is_some() { flags | MORE } else { flags };
            messages.push(self.seal_part(ty, flags, rid, part));
        }
        messages
    }

    pub fn open(&mut self, message: &[u8]) -> Result<Option<(u8, u8, u32, Vec<u8>)>, Refusal> {
        let result = self.open_part(message);
        if result.is_err() {
            self.recv.next = None;
            self.send.next = None;
            self.partial = None;
        }
        result
    }

    fn open_part(&mut self, message: &[u8]) -> Result<Option<(u8, u8, u32, Vec<u8>)>, Refusal> {
        if !(FRAME_HEADER + TAG..=FRAME_HEADER + PART + TAG).contains(&message.len()) { return Err(Refusal) }
        let nonce = self.recv.nonce().ok_or(Refusal)?;
        let mut plain = self.recv.cipher.open(&nonce, &[], message).ok_or(Refusal)?;
        let (ty, flags) = (plain[0], plain[1]);
        let rid = u32::from_be_bytes(plain[2..6].try_into().unwrap());
        let part = &plain[FRAME_HEADER..];
        let payload = if let Some((prior_ty, prior_rid, mut bytes)) = self.partial.take() {
            if (ty, rid) != (prior_ty, prior_rid) || part.len() > self.max_joined - bytes.len() { return Err(Refusal) }
            bytes.extend_from_slice(part);
            bytes
        } else {
            let len = part.len();
            if len > self.max_joined { return Err(Refusal) }
            plain.copy_within(FRAME_HEADER.., 0);
            plain.truncate(len);
            plain
        };
        if flags & MORE != 0 {
            self.partial = Some((ty, rid, payload));
            Ok(None)
        } else {
            Ok(Some((ty, flags, rid, payload)))
        }
    }
}

/// The browser half, for tests.
#[cfg(any(test, feature = "test-hooks"))]
pub struct BrowserProof {
    labels: &'static Labels,
    key: Arc<dyn Signer>,
    mode: Mode,
    t0: [u8; 32],
    nonce: [u8; 16],
    eph: Secret<97>,
    label: String,
    g: Option<Vec<u8>>,
    started: bool,
    linked: Option<Linked>,
    kem_m: Option<Secret<32>>,
}

#[cfg(any(test, feature = "test-hooks"))]
impl BrowserProof {
    pub fn new(labels: &'static Labels, key: Arc<dyn Signer>, mode: Mode, fingerprint: [u8; 32], label: &str) -> io::Result<Self> {
        let mut nonce = [0; 16];
        tls::os_random(&mut nonce)?;
        Ok(Self { labels, key, t0: mode.t0(labels, &fingerprint), mode, nonce, eph: Secret(tls::generate_p256()?), label: label.into(),
            g: None, started: false, linked: None, kem_m: None })
    }

    /// The counterpart of [`HostProof::fixed`].
    pub fn fixed(labels: &'static Labels, key: Arc<dyn Signer>, mode: Mode, fingerprint: [u8; 32], label: &str, nonce: [u8; 16],
                 eph: [u8; 97], kem_m: [u8; 32]) -> Self {
        Self { labels, key, t0: mode.t0(labels, &fingerprint), mode, nonce, eph: Secret(eph), label: label.into(),
            g: None, started: false, linked: None, kem_m: Some(Secret(kem_m)) }
    }

    pub fn gate(&mut self, versions: &[u16]) -> Result<Vec<u8>, Refusal> {
        if self.started || !(1..=8).contains(&versions.len()) || self.label.len() > 64 { return Err(Refusal) }
        self.started = true;
        let mut g = vec![1, versions.len() as u8];
        for v in versions { g.extend_from_slice(&v.to_be_bytes()) }
        g.extend_from_slice(&self.nonce);
        let mac_b = mac(&self.mode.gate, &[b"b", &self.t0, &g]);
        let message = [&g[..], &mac_b].concat();
        self.g = Some(g);
        Ok(message)
    }

    pub fn receive(&mut self, message: &[u8]) -> Result<Option<Vec<u8>>, Refusal> {
        let g = self.g.take().ok_or(Refusal)?;
        if message.len() != 1413 || message[0] != 2 { return Err(Refusal) }
        let version = &message[1..3];
        if version != VERSION || !g[2..g.len()-16].chunks_exact(2).any(|v| v == version) { return Err(Refusal) }
        let nonce = &message[3..19];
        if !constant_time_eq(&message[19..35], &mac(&self.mode.gate, &[b"h", &self.t0, &g, version, nonce])) {
            return Err(Refusal)
        }
        let remote_eph: &PublicKey = message[35..100].try_into().unwrap();
        let host: &PublicKey = message[100..165].try_into().unwrap();
        if let Some(pin) = &self.mode.device {
            if !constant_time_eq(pin, host) { return Err(Refusal) }
        }
        let ek = &message[165..1349];
        let t1 = hash(&[&self.t0, &g, version, nonce, remote_eph, host, ek]);
        verify(self.labels, host, &t1, &message[1349..])?;
        let ek = mlkem768::EncapsulationKey::from_bytes(ek).map_err(|_| Refusal)?;
        let (ct, pq) = match self.kem_m.take() {
            Some(m) => mlkem768::encaps_from_seed(&ek, &m.0),
            None => mlkem768::encaps(&ek).map_err(|_| Refusal)?,
        };
        let eph = &self.eph.0[..65];
        let public = self.key.public();
        let label = self.label.as_bytes();
        let len = [label.len() as u8];
        let t2 = hash(&[&t1, eph, ct.as_bytes(), &public, &len, label]);
        let shared = Secret(tls::ecdh_p256(&self.eph.0, remote_eph).map_err(|_| Refusal)?);
        let okm = traffic_keys(self.labels, shared, pq, &t2);
        let sig = sign(self.labels, &*self.key, &t2)?;
        self.linked = Some(Linked::new(*host, "", okm)?);
        Ok(Some([&[3][..], eph, &public, ct.as_bytes(), &sig, &len, label].concat()))
    }

    pub fn done(&mut self) -> Option<Linked> { self.linked.take() }
}

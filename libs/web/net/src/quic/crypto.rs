//! RFC 9001 packet protection. A key update preserves the header protection key.
//!
//! The three TLS 1.3 suites: `TLS_AES_128_GCM_SHA256`, `TLS_AES_256_GCM_SHA384` and
//! `TLS_CHACHA20_POLY1305_SHA256`. Packet keys are expanded with the suite's own hash
//! (`TlsCipherSuite::hkdf_expand_label`), so an AES-256 secret is 48 bytes of SHA-384.
use super::{invalid, wire, Result};
use makepad_os_net::{
    aead_ext::{Aes256, Aes256Gcm, ChaCha20Poly1305},
    crypto::{self, Aes128, Aes128Gcm},
    tls13_verify::{HashBuf, TlsCipherSuite},
};
pub const INITIAL_SALT: [u8; 20] = [
    0x38, 0x76, 0x2c, 0xf7, 0xf5, 0x59, 0x34, 0xb3, 0x4d, 0x17, 0x9a, 0xe6, 0xa4, 0xc8, 0x0c, 0xad, 0xcc, 0xbb,
    0x7f, 0x0a,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suite {
    Aes128,
    Aes256,
    ChaCha20,
}
impl Suite {
    /// The TLS 1.3 cipher suite: its hash drives the key schedule.
    pub fn tls(self) -> TlsCipherSuite {
        match self {
            Self::Aes128 => TlsCipherSuite::Aes128GcmSha256,
            Self::Aes256 => TlsCipherSuite::Aes256GcmSha384,
            Self::ChaCha20 => TlsCipherSuite::ChaCha20Poly1305Sha256,
        }
    }
    /// The suite of a TLS cipher suite code point.
    pub fn from_code(code: u16) -> Option<Self> {
        match code {
            0x1301 => Some(Self::Aes128),
            0x1302 => Some(Self::Aes256),
            0x1303 => Some(Self::ChaCha20),
            _ => None,
        }
    }
    pub fn code(self) -> u16 {
        self.tls() as u16
    }
}
pub(crate) fn expand<const N: usize>(secret: &[u8; 32], label: &str, context: &[u8]) -> [u8; N] {
    let mut out = [0; N];
    TlsCipherSuite::Aes128GcmSha256.hkdf_expand_label(&HashBuf::from_slice(secret), label, context, &mut out);
    out
}
#[derive(Clone)]
enum Cipher {
    Aes(Aes128Gcm),
    Aes256(Aes256Gcm),
    ChaCha(ChaCha20Poly1305),
}
#[derive(Clone)]
enum HeaderKey {
    Aes(Aes128, Option<crypto::Aes128Ecb>),
    Aes256(Aes256),
    ChaCha([u8; 32]),
}
#[derive(Clone)]
pub struct PacketKeys {
    secret: HashBuf,
    suite: Suite,
    cipher: Cipher,
    hp: HeaderKey,
    iv: [u8; 12],
}
/// `HKDF-Expand-Label(secret, label, "", N)` with `suite`'s hash.
fn label<const N: usize>(suite: Suite, secret: &HashBuf, label: &str) -> [u8; N] {
    let mut out = [0; N];
    suite.tls().hkdf_expand_label(secret, label, &[], &mut out);
    out
}
impl PacketKeys {
    /// Keys from a 32-byte (SHA-256 suite) traffic secret.
    pub fn from_secret(secret: [u8; 32], suite: Suite) -> Self {
        Self::from_traffic_secret(&HashBuf::from_slice(&secret), suite)
    }
    /// Keys from a traffic secret as long as `suite`'s hash (48 bytes for AES-256).
    pub fn from_traffic_secret(secret: &HashBuf, suite: Suite) -> Self {
        assert_eq!(secret.as_slice().len(), suite.tls().hash_len(), "traffic secret length");
        let hp = match suite {
            Suite::Aes128 => HeaderKey::Aes(Aes128::new(&label(suite, secret, "quic hp")), makepad_web_net_aes::aes128_ecb()),
            Suite::Aes256 => HeaderKey::Aes256(Aes256::new(&label(suite, secret, "quic hp"))),
            Suite::ChaCha20 => HeaderKey::ChaCha(label(suite, secret, "quic hp")),
        };
        Self::with_hp(*secret, suite, hp)
    }
    fn with_hp(secret: HashBuf, suite: Suite, hp: HeaderKey) -> Self {
        let cipher = match suite {
            Suite::Aes128 => {
                let mut aead = Aes128Gcm::new(&label(suite, &secret, "quic key"));
                if let Some(backend) = makepad_network::makepad_os_tls::aes128_gcm_backend() { aead.set_backend(backend); }
                Cipher::Aes(aead)
            }
            Suite::Aes256 => {
                let mut aead = Aes256Gcm::new(&label(suite, &secret, "quic key"));
                if let Some(backend) = makepad_web_net_aes::aes256_gcm() { aead.set_backend(backend); }
                Cipher::Aes256(aead)
            }
            Suite::ChaCha20 => Cipher::ChaCha(ChaCha20Poly1305::new(&label(suite, &secret, "quic key"))),
        };
        Self { secret, suite, cipher, hp, iv: label(suite, &secret, "quic iv") }
    }
    pub fn updated(&self) -> Self {
        let next = self.suite.tls().derive_secret(&self.secret, "quic ku", &HashBuf::zero(0));
        Self::with_hp(next, self.suite, self.hp.clone())
    }
    fn nonce(&self, pn: u64) -> [u8; 12] {
        let mut iv = self.iv;
        for (x, y) in iv[4..].iter_mut().zip(pn.to_be_bytes()) {
            *x ^= y;
        }
        iv
    }
    pub fn mask(&self, sample: &[u8; 16]) -> [u8; 5] {
        match &self.hp {
            HeaderKey::Aes(k, Some(ecb)) => k.encrypt_block_with(sample, *ecb)[..5].try_into().unwrap(),
            HeaderKey::Aes(k, None) => k.encrypt_block(sample)[..5].try_into().unwrap(),
            HeaderKey::Aes256(k) => k.encrypt_block(sample)[..5].try_into().unwrap(),
            HeaderKey::ChaCha(k) => chacha_mask(k, sample),
        }
    }
    pub fn seal(&self, mut header: Vec<u8>, pn: u64, plain: &[u8]) -> Result<Vec<u8>> {
        let first = *header.first().ok_or_else(|| invalid("empty header"))?;
        let n = (first & 3) as usize + 1;
        let pos =
            header.len().checked_sub(n).filter(|p| *p > 0).ok_or_else(|| invalid("truncated packet number"))?;
        if pn > wire::MAX_VARINT || header[pos..] != pn.to_be_bytes()[8 - n..] {
            return Err(invalid("packet number does not match header"));
        }
        let mut sealed = Vec::with_capacity(plain.len() + 16);
        match &self.cipher {
            Cipher::Aes(a) => a.seal(&self.nonce(pn), &header, plain, &mut sealed),
            Cipher::Aes256(a) => a.seal(&self.nonce(pn), &header, plain, &mut sealed),
            Cipher::ChaCha(a) => a.seal_into(&self.nonce(pn), &header, plain, &mut sealed),
        }
        header.extend(sealed);
        let sample = header.get(pos + 4..pos + 20).ok_or_else(|| invalid("packet too short for protection"))?;
        let mask = self.mask(sample.try_into().unwrap());
        header[0] ^= mask[0] & if first & 128 != 0 { 15 } else { 31 };
        for i in 0..n {
            header[pos + i] ^= mask[1 + i];
        }
        Ok(header)
    }
    /// The unmasked first byte is authenticated before flags become visible.
    pub fn open(&self, packet: &[u8], pos: usize, expected: u64) -> Result<(u64, u8, Vec<u8>)> {
        let tail = packet
            .get(pos..)
            .filter(|v| pos > 0 && v.len() >= 20)
            .ok_or_else(|| invalid("missing protection sample"))?;
        let mask = self.mask(tail[4..20].try_into().unwrap());
        let long = packet[0] & 128 != 0;
        let first = packet[0] ^ (mask[0] & if long { 15 } else { 31 });
        let n = (first & 3) as usize + 1;
        let mut header = packet[..pos + n].to_vec();
        header[0] = first;
        let mut low = 0;
        for i in 0..n {
            header[pos + i] ^= mask[i + 1];
            low = low << 8 | u32::from(header[pos + i]);
        }
        let pn = wire::reconstruct(expected, low, n)?;
        let mut out = Vec::new();
        let ct = &tail[n..];
        let ok = match &self.cipher {
            Cipher::Aes(a) => a.open(&self.nonce(pn), &header, ct, &mut out),
            Cipher::Aes256(a) => a.open(&self.nonce(pn), &header, ct, &mut out),
            Cipher::ChaCha(a) => a.open_into(&self.nonce(pn), &header, ct, &mut out),
        };
        if !ok {
            return Err(invalid("packet authentication failed"));
        }
        Ok((pn, first, out))
    }
}
pub fn initial_secrets(dcid: &[u8]) -> ([u8; 32], [u8; 32]) {
    let prk = crypto::hkdf_extract(&INITIAL_SALT, dcid);
    (expand(&prk, "client in", &[]), expand(&prk, "server in", &[]))
}
pub fn initial_keys(dcid: &[u8]) -> (PacketKeys, PacketKeys) {
    let (a, b) = initial_secrets(dcid);
    (PacketKeys::from_secret(a, Suite::Aes128), PacketKeys::from_secret(b, Suite::Aes128))
}
pub fn retry_tag(original_dcid: &[u8], header_and_token: &[u8]) -> Result<[u8; 16]> {
    if original_dcid.len() > 20 {
        return Err(invalid("CID too long"));
    }
    let mut aad = vec![original_dcid.len() as u8];
    aad.extend(original_dcid);
    aad.extend(header_and_token);
    let mut out = Vec::new();
    crypto::aes128_gcm_seal(
        &[0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e],
        &[0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb],
        &aad,
        &[],
        &mut out,
    );
    Ok(out.try_into().unwrap())
}
// RFC 9001 §5.4.4 needs a raw block with an arbitrary counter. The workspace
// AEAD exposes encryption starting at counter one; its block API is private.
fn chacha_mask(key: &[u8; 32], sample: &[u8; 16]) -> [u8; 5] {
    fn quarter(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        for (i, j) in [(16, 12), (8, 7)] {
            v[a] = v[a].wrapping_add(v[b]);
            v[d] = (v[d] ^ v[a]).rotate_left(i);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_left(j);
        }
    }
    let mut state = [0; 16];
    for (dst, src) in state
        .iter_mut()
        .zip(b"expand 32-byte k".chunks_exact(4).chain(key.chunks_exact(4)).chain(sample.chunks_exact(4)))
    {
        *dst = u32::from_le_bytes(src.try_into().unwrap());
    }
    let mut v = state;
    for _ in 0..10 {
        for i in 0..4 {
            quarter(&mut v, i, i + 4, i + 8, i + 12);
        }
        for i in 0..4 {
            quarter(&mut v, i, 4 + (i + 1) % 4, 8 + (i + 2) % 4, 12 + (i + 3) % 4);
        }
    }
    let mut out = [0; 5];
    out[..4].copy_from_slice(&v[0].wrapping_add(state[0]).to_le_bytes());
    out[4] = v[1].wrapping_add(state[1]) as u8;
    out
}

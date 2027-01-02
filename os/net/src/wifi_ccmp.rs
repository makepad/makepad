//! RSN key derivation, key wrapping integrity and CCMP-128 (8-octet MIC).
#![forbid(unsafe_code)]

use crate::crypto::{constant_time_eq, hmac_sha256, Aes128};
use crate::wifi_mac::Header;
use alloc::vec::Vec;

#[derive(Clone)]
struct Sha1 {
    state: [u32; 5],
    block: [u8; 64],
    len: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self { state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0], block: [0; 64], len: 0 }
    }

    fn update(&mut self, mut bytes: &[u8]) {
        let mut used = (self.len % 64) as usize;
        self.len = self.len.wrapping_add(bytes.len() as u64);
        while !bytes.is_empty() {
            let count = bytes.len().min(64 - used);
            self.block[used..used + count].copy_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            used += count;
            if used == 64 {
                let mut words = [0u32; 80];
                for (i, chunk) in self.block.chunks_exact(4).enumerate() {
                    words[i] = u32::from_be_bytes(chunk.try_into().unwrap());
                }
                for i in 16..80 {
                    words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
                }
                let [mut a, mut b, mut c, mut d, mut e] = self.state;
                for (i, word) in words.iter().enumerate() {
                    let (f, k) = match i {
                        0..20 => ((b & c) | (!b & d), 0x5a827999),
                        20..40 => (b ^ c ^ d, 0x6ed9eba1),
                        40..60 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                        _ => (b ^ c ^ d, 0xca62c1d6),
                    };
                    let next = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*word);
                    (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
                }
                for (state, add) in self.state.iter_mut().zip([a, b, c, d, e]) {
                    *state = state.wrapping_add(add);
                }
                used = 0;
            }
        }
    }

    fn finish(mut self) -> [u8; 20] {
        let bits = self.len.wrapping_mul(8).to_be_bytes();
        let pad_len = 64 - (self.len.wrapping_add(8) % 64) as usize;
        let mut pad = [0; 64];
        pad[0] = 0x80;
        self.update(&pad[..pad_len]);
        self.update(&bits);
        core::array::from_fn(|i| self.state[i / 4].to_be_bytes()[i % 4])
    }
}

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut sha = Sha1::new();
    sha.update(data);
    sha.finish()
}

struct HmacSha1 {
    inner: Sha1,
    outer: Sha1,
}

impl HmacSha1 {
    fn new(key: &[u8]) -> Self {
        let mut block = [0; 64];
        if key.len() > 64 {
            block[..20].copy_from_slice(&sha1(key));
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let mut inner = Sha1::new();
        let mut outer = Sha1::new();
        inner.update(&block.map(|b| b ^ 0x36));
        outer.update(&block.map(|b| b ^ 0x5c));
        Self { inner, outer }
    }

    fn digest(&self, parts: &[&[u8]]) -> [u8; 20] {
        let mut inner = self.inner.clone();
        let mut outer = self.outer.clone();
        for part in parts {
            inner.update(part);
        }
        outer.update(&inner.finish());
        outer.finish()
    }
}

pub fn hmac_sha1(key: &[u8], parts: &[&[u8]]) -> [u8; 20] {
    HmacSha1::new(key).digest(parts)
}

pub fn pbkdf2_hmac_sha1(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    assert!(iterations > 0);
    let mac = HmacSha1::new(password);
    for (i, chunk) in out.chunks_mut(20).enumerate() {
        let index = u32::try_from(i + 1).expect("PBKDF2 block index");
        let mut u = mac.digest(&[salt, &index.to_be_bytes()]);
        let mut folded = u;
        for _ in 1..iterations {
            u = mac.digest(&[&u]);
            for (dst, b) in folded.iter_mut().zip(u) {
                *dst ^= b;
            }
        }
        chunk.copy_from_slice(&folded[..chunk.len()]);
    }
}

pub fn wpa2_pmk(passphrase: &[u8], ssid: &[u8]) -> [u8; 32] {
    let mut pmk = [0; 32];
    pbkdf2_hmac_sha1(passphrase, ssid, 4096, &mut pmk);
    pmk
}

/// IEEE 802.11 KDF-Hash-Length uses little-endian 16-bit counters and bit length.
pub(crate) fn kdf_sha256(key: &[u8], label: &[u8], context: &[u8], out: &mut [u8]) {
    let bits = u16::try_from(out.len() * 8).unwrap().to_le_bytes();
    for (i, chunk) in out.chunks_mut(32).enumerate() {
        let counter = (i as u16 + 1).to_le_bytes();
        let digest = hmac_sha256(key, &[&counter, label, context, &bits]);
        chunk.copy_from_slice(&digest[..chunk.len()]);
    }
}

fn ptk_context(aa: [u8; 6], spa: [u8; 6], a: &[u8; 32], s: &[u8; 32]) -> [u8; 76] {
    let mut context = [0; 76];
    context[..6].copy_from_slice(&aa.min(spa));
    context[6..12].copy_from_slice(&aa.max(spa));
    context[12..44].copy_from_slice(a.min(s));
    context[44..].copy_from_slice(a.max(s));
    context
}

/// Key confirmation key, key encryption key, and CCMP temporal key, in wire derivation order.
pub(crate) type Ptk = ([u8; 16], [u8; 16], [u8; 16]);
const PTK_LABEL: &[u8] = b"Pairwise key expansion";

fn split_ptk(ptk: &[u8; 48]) -> Ptk {
    (ptk[..16].try_into().unwrap(), ptk[16..32].try_into().unwrap(), ptk[32..].try_into().unwrap())
}

pub fn derive_ptk_sha1(pmk: &[u8; 32], aa: [u8; 6], spa: [u8; 6], anonce: &[u8; 32], snonce: &[u8; 32]) -> Ptk {
    let context = ptk_context(aa, spa, anonce, snonce);
    let mut ptk = [0; 48];
    for (i, chunk) in ptk.chunks_mut(20).enumerate() {
        let mac = hmac_sha1(pmk, &[PTK_LABEL, &[0], &context, &[i as u8]]);
        chunk.copy_from_slice(&mac[..chunk.len()]);
    }
    split_ptk(&ptk)
}

pub fn derive_ptk_sha256(pmk: &[u8; 32], aa: [u8; 6], spa: [u8; 6], anonce: &[u8; 32], snonce: &[u8; 32]) -> Ptk {
    let mut ptk = [0; 48];
    kdf_sha256(pmk, PTK_LABEL, &ptk_context(aa, spa, anonce, snonce), &mut ptk);
    split_ptk(&ptk)
}

pub fn aes128_key_unwrap(kek: &[u8; 16], wrapped: &[u8]) -> Option<Vec<u8>> {
    if wrapped.len() < 24 || wrapped.len() % 8 != 0 {
        return None;
    }
    let aes = Aes128::new(kek);
    let mut a = u64::from_be_bytes(wrapped[..8].try_into().ok()?);
    let mut out = wrapped[8..].to_vec();
    let n = (out.len() / 8) as u64;
    for j in (0..6).rev() {
        for (i, word) in out.chunks_exact_mut(8).enumerate().rev() {
            let mut input = [0; 16];
            input[..8].copy_from_slice(&(a ^ (n * j + i as u64 + 1)).to_be_bytes());
            input[8..].copy_from_slice(word);
            let b = aes.decrypt_block(&input);
            a = u64::from_be_bytes(b[..8].try_into().unwrap());
            word.copy_from_slice(&b[8..]);
        }
    }
    constant_time_eq(&a.to_be_bytes(), &[0xa6; 8]).then_some(out)
}

fn mac_block(aes: &Aes128, state: &mut [u8; 16], bytes: &[u8]) {
    for (x, y) in state.iter_mut().zip(bytes) {
        *x ^= y;
    }
    *state = aes.encrypt_block(state);
}

pub(crate) fn cmac(key: &[u8; 16], msg: &[u8]) -> [u8; 16] {
    fn double(x: u128) -> u128 {
        (x << 1) ^ (0x87 & 0u128.wrapping_sub(x >> 127))
    }
    let aes = Aes128::new(key);
    let k1 = double(u128::from_be_bytes(aes.encrypt_block(&[0; 16])));
    let mut state = [0; 16];
    let last = msg.len().saturating_sub(1) / 16 * 16;
    for block in msg[..last].chunks_exact(16) {
        mac_block(&aes, &mut state, block);
    }
    let tail = &msg[last..];
    let mut final_block = if tail.len() == 16 { k1 } else { double(k1) }.to_be_bytes();
    for (x, y) in final_block.iter_mut().zip(tail) {
        *x ^= y;
    }
    if tail.len() < 16 {
        final_block[tail.len()] ^= 0x80;
    }
    mac_block(&aes, &mut state, &final_block);
    state
}

pub(crate) const MAX_PN: u64 = (1 << 48) - 1;

/// RFC 3610 CCM with L=2, M=8 and a short AAD (at most 30 octets for CCMP).
fn ccm_tag(aes: &Aes128, nonce: &[u8; 13], aad: &[u8], plain: &[u8]) -> [u8; 8] {
    let mut b0 = [0; 16];
    b0[0] = 0x59;
    b0[1..14].copy_from_slice(nonce);
    b0[14..].copy_from_slice(&(plain.len() as u16).to_be_bytes());
    let mut state = aes.encrypt_block(&b0);
    let mut encoded_aad = [0; 32];
    encoded_aad[..2].copy_from_slice(&(aad.len() as u16).to_be_bytes());
    encoded_aad[2..2 + aad.len()].copy_from_slice(aad);
    for block in encoded_aad[..2 + aad.len()].chunks(16) {
        mac_block(aes, &mut state, block);
    }
    for block in plain.chunks(16) {
        mac_block(aes, &mut state, block);
    }
    let s0 = counter_block(aes, nonce, 0);
    core::array::from_fn(|i| state[i] ^ s0[i])
}

fn counter_block(aes: &Aes128, nonce: &[u8; 13], count: u16) -> [u8; 16] {
    let mut block = [0; 16];
    block[0] = 1;
    block[1..14].copy_from_slice(nonce);
    block[14..].copy_from_slice(&count.to_be_bytes());
    aes.encrypt_block(&block)
}

fn ccm_xor(aes: &Aes128, nonce: &[u8; 13], data: &mut [u8]) {
    for (i, chunk) in data.chunks_mut(16).enumerate() {
        let mask = counter_block(aes, nonce, (i + 1) as u16);
        for (x, y) in chunk.iter_mut().zip(mask) {
            *x ^= y;
        }
    }
}

struct CcmpHeader {
    nonce: [u8; 13],
    aad: [u8; 30],
    aad_len: usize,
}

impl CcmpHeader {
    fn new(raw: &[u8], pn: u64) -> Option<Self> {
        let h = Header::parse(raw).ok()?;
        if raw.len() != h.len || !h.protected() {
            return None;
        }
        let mut aad = [0; 30];
        aad[0] = if h.is_data() { raw[0] & 0x8f } else { raw[0] };
        aad[1] = raw[1] & 0xc7;
        if h.is_qos() {
            aad[1] &= 0x7f;
        }
        aad[2..20].copy_from_slice(&raw[4..22]);
        aad[20] = raw[22] & 0xf;
        let mut aad_len = 22;
        if h.has_addr4() {
            aad[22..28].copy_from_slice(&raw[24..30]);
            aad_len += 6;
        }
        let mut nonce = [0; 13];
        if let Some(qos) = h.qos {
            aad[aad_len] = qos & 15;
            aad_len += 2;
            nonce[0] = qos & 15;
        } else if !h.is_data() {
            nonce[0] = 0x10;
        }
        nonce[1..7].copy_from_slice(&h.a2);
        nonce[7..].copy_from_slice(&pn.to_be_bytes()[2..]);
        Some(Self { aad, aad_len, nonce })
    }
}

/// The length of the CCMP header before the ciphertext.
pub const CCMP_HEADER: usize = 8;

/// Returns the CCMP header, ciphertext and MIC, or an empty vector for invalid inputs.
/// The caller supplies the final MAC header with Protected set; PN zero is reserved.
pub fn ccmp_encrypt(tk: &[u8; 16], key_id: u8, pn: u64, hdr_80211: &[u8], plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(CCMP_HEADER + plain.len() + 8);
    out.extend_from_slice(&[0; CCMP_HEADER]);
    out.extend_from_slice(plain);
    let Some(mic) = ccmp_encrypt_in_place(tk, key_id, pn, hdr_80211, &mut out) else { return Vec::new() };
    out.extend_from_slice(&mic);
    out
}

/// `ccmp_encrypt` of `body`, which has room for the CCMP header and then the plaintext. Returns
/// the MIC that follows it, or `None` with `body` as it was for invalid inputs.
pub fn ccmp_encrypt_in_place(tk: &[u8; 16], key_id: u8, pn: u64, hdr_80211: &[u8], body: &mut [u8]) -> Option<[u8; 8]> {
    let (head, data) = body.split_first_chunk_mut::<CCMP_HEADER>()?;
    if key_id > 3 || !(1..=MAX_PN).contains(&pn) || data.len() > u16::MAX as usize {
        return None;
    }
    let h = CcmpHeader::new(hdr_80211, pn)?;
    let p = pn.to_le_bytes();
    *head = [p[0], p[1], 0, 0x20 | (key_id << 6), p[2], p[3], p[4], p[5]];
    let aes = Aes128::new(tk);
    let mic = ccm_tag(&aes, &h.nonce, &h.aad[..h.aad_len], data);
    ccm_xor(&aes, &h.nonce, data);
    Some(mic)
}

pub(crate) fn ccmp_key_pn(body: &[u8]) -> Option<(u8, u64)> {
    if body.len() < 16 || body.len() - 16 > u16::MAX as usize || body[2] != 0 || body[3] & 0x3f != 0x20 {
        return None;
    }
    let pn = u64::from_le_bytes([body[0], body[1], body[4], body[5], body[6], body[7], 0, 0]);
    Some((body[3] >> 6, pn))
}

pub fn ccmp_decrypt(tk: &[u8; 16], hdr_80211: &[u8], ccmp_body: &[u8], min_pn: u64) -> Option<(u64, Vec<u8>)> {
    let mut body = ccmp_body.to_vec();
    let (pn, plain) = ccmp_decrypt_in_place(tk, hdr_80211, &mut body, min_pn)?;
    Some((pn, plain.to_vec()))
}

/// `ccmp_decrypt` within `body`: returns where in it the plaintext lies. On a wrong MIC the
/// decrypted payload bytes are zeroed before returning `None`.
pub fn ccmp_decrypt_in_place<'a>(tk: &[u8; 16], hdr_80211: &[u8], body: &'a mut [u8], min_pn: u64) -> Option<(u64, &'a mut [u8])> {
    let (_, pn) = ccmp_key_pn(body)?;
    if pn <= min_pn {
        return None;
    }
    let h = CcmpHeader::new(hdr_80211, pn)?;
    let aes = Aes128::new(tk);
    let (plain, mic) = body[CCMP_HEADER..].split_last_chunk_mut::<8>()?;
    ccm_xor(&aes, &h.nonce, plain);
    let tag = ccm_tag(&aes, &h.nonce, &h.aad[..h.aad_len], plain);
    if !constant_time_eq(&tag, mic) {
        plain.fill(0);
        return None;
    }
    Some((pn, plain))
}

#[cfg(test)]
pub(crate) fn hex<const N: usize>(text: &str) -> [u8; N] {
    assert_eq!(text.len(), 2 * N);
    core::array::from_fn(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wpa2_pbkdf2_rfc6070_and_ieee80211_annex_j_vectors() {
        let mut dk = [0; 20];
        pbkdf2_hmac_sha1(b"password", b"salt", 1, &mut dk);
        assert_eq!(dk, hex("0c60c80f961f0e71f3a9b524af6012062fe037a6"));
        pbkdf2_hmac_sha1(b"password", b"salt", 4096, &mut dk);
        assert_eq!(dk, hex("4b007901b765489abead49d926f721d065a429c1"));
        assert_eq!(wpa2_pmk(b"password", b"IEEE"), hex("f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e"));
        let kek = hex("000102030405060708090a0b0c0d0e0f");
        let mut wrapped = hex::<24>("1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5");
        assert_eq!(aes128_key_unwrap(&kek, &wrapped).unwrap(), hex::<16>("00112233445566778899aabbccddeeff"));
        wrapped[3] ^= 1;
        assert!(aes128_key_unwrap(&kek, &wrapped).is_none());
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        assert_eq!(cmac(&key, &[]), hex("bb1d6929e95937287fa37d129b756746"));
        assert_eq!(cmac(&key, &hex::<16>("6bc1bee22e409f96e93d7e117393172a")), hex("070a16b46b4d4144f79bdd9dd04a287c"));
    }

    #[test]
    fn wpa2_ccmp_rfc3610_packet_vector_one() {
        let aes = Aes128::new(&hex("c0c1c2c3c4c5c6c7c8c9cacbcccdcecf"));
        let nonce = hex("00000003020100a0a1a2a3a4a5");
        let mut payload: Vec<u8> = (8..=30).collect();
        let tag = ccm_tag(&aes, &nonce, &[0, 1, 2, 3, 4, 5, 6, 7], &payload);
        ccm_xor(&aes, &nonce, &mut payload);
        payload.extend_from_slice(&tag);
        assert_eq!(payload, hex::<31>("588c979a61c663d2f066d0c2c0f989806d5f6b61dac38417e8d12cfdf926e0"));
    }
}

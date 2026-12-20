//! FIPS 203 ML-KEM-768. TLS supplies the independent random inputs to the
//! deterministic algorithms in section 6. The private key never leaves this module.
//!
//! The on-device network domain builds from its own source store without Cargo.
//! Adapted from Makepad's platform/network/src/mlkem.rs (polynomial arithmetic)
//! and libs/web/crypto/src/keccak.rs (FIPS 202 permutation).
#![forbid(unsafe_code)]

use std::ops::{Deref, DerefMut};

pub const EK_LEN: usize = PKE_KEY_BYTES + 32;
pub const CT_LEN: usize = 32 * (10 * K + 4);
const H_OFFSET: usize = PKE_KEY_BYTES + EK_LEN;
const Z_OFFSET: usize = H_OFFSET + 32;
const DK_LEN: usize = Z_OFFSET + 32;

// Best-effort clearing of owned key and scratch buffers in safe Rust.
pub(crate) struct Secret<T: Copy + Default, const N: usize>([T; N]);

impl<T: Copy + Default, const N: usize> Deref for Secret<T, N> {
    type Target = [T; N];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Copy + Default, const N: usize> DerefMut for Secret<T, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T: Copy + Default, const N: usize> Drop for Secret<T, N> {
    fn drop(&mut self) {
        self.0.fill(T::default());
        std::hint::black_box(&mut self.0);
    }
}

const RC: [u64; 24] = [
    0x0000000000000001, 0x0000000000008082, 0x800000000000808a, 0x8000000080008000,
    0x000000000000808b, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
    0x000000000000008a, 0x0000000000000088, 0x0000000080008009, 0x000000008000000a,
    0x000000008000808b, 0x800000000000008b, 0x8000000000008089, 0x8000000000008003,
    0x8000000000008002, 0x8000000000000080, 0x000000000000800a, 0x800000008000000a,
    0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
];
/// Lane visiting order of the combined rho and pi steps, with each rotation.
const PI: [usize; 24] =
    [10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1];
const RHO: [u32; 24] = [1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44];

/// Keccak-f[1600].
fn permute(a: &mut [u64; 25]) {
    for rc in RC {
        let c: [u64; 5] = core::array::from_fn(|x| a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20]);
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                a[x + 5 * y] ^= d;
            }
        }
        let mut carried = a[1];
        for (at, turn) in PI.into_iter().zip(RHO) {
            let next = a[at];
            a[at] = carried.rotate_left(turn);
            carried = next;
        }
        for row in a.chunks_exact_mut(5) {
            let b: [u64; 5] = core::array::from_fn(|x| row[x]);
            for x in 0..5 {
                row[x] = b[x] ^ (!b[(x + 1) % 5] & b[(x + 2) % 5]);
            }
        }
        a[0] ^= rc;
    }
}

// FIPS 202. Absorb the input fragments and pad, leaving the state ready
// to squeeze one rate block at a time (SampleNTT needs an unbounded XOF).
pub(crate) struct Sponge {
    lanes: Secret<u64, 25>,
    rate: usize,
}

impl Sponge {
    pub(crate) fn new(rate: usize, suffix: u8, parts: &[&[u8]]) -> Self {
        let mut lanes = Secret([0; 25]);
        let mut pos = 0;
        for &part in parts {
            for &byte in part {
                lanes[pos / 8] ^= u64::from(byte) << (8 * (pos % 8));
                pos += 1;
                if pos == rate {
                    permute(&mut lanes);
                    pos = 0;
                }
            }
        }
        lanes[pos / 8] ^= u64::from(suffix) << (8 * (pos % 8));
        lanes[rate / 8 - 1] ^= 1 << 63;
        Self { lanes, rate }
    }

    pub(crate) fn block<const SIZE: usize>(&mut self) -> Secret<u8, SIZE> {
        debug_assert!(SIZE <= self.rate && SIZE % 8 == 0);
        permute(&mut self.lanes);
        let mut out = Secret([0; SIZE]);
        for (bytes, word) in out.chunks_exact_mut(8).zip(self.lanes.iter()) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

fn sha3_256(input: &[u8]) -> [u8; 32] {
    Sponge::new(136, 0x06, &[input]).block::<32>().0
}

fn g(left: &[u8], right: &[u8]) -> Secret<u8, 64> {
    Sponge::new(72, 0x06, &[left, right]).block()
}

pub(crate) fn shake256<const SIZE: usize>(parts: &[&[u8]]) -> Secret<u8, SIZE> {
    Sponge::new(136, 0x1f, parts).block()
}

const Q: i16 = 3329;
const K: usize = 3;
const N: usize = 256;
const POLY_BYTES: usize = 384;
const PKE_KEY_BYTES: usize = K * POLY_BYTES;
type Poly = Secret<i16, N>;

fn zero_poly() -> Poly {
    Secret([0; N])
}

// Tables contain Montgomery-scaled powers of 17. All polynomial coefficients
// themselves stay in ordinary representation, including in the NTT domain.
const fn roots(quadratic: bool) -> [i16; 128] {
    let mut powers = [0i32; 256];
    powers[0] = (1 << 16) % Q as i32;
    let mut i = 1;
    while i < 256 {
        powers[i] = powers[i - 1] * 17 % Q as i32;
        i += 1;
    }
    let mut table = [0; 128];
    i = 0;
    while i < 128 {
        let exponent = (i as u8).reverse_bits() as usize >> 1;
        table[i] = powers[if quadratic { 2 * exponent + 1 } else { exponent }] as i16;
        i += 1;
    }
    table
}
const ZETA: [i16; 128] = roots(false);
const GAMMA: [i16; 128] = roots(true);

/// x/R mod q with R = 2^16. Inputs here are products of reduced coefficients.
fn montgomery(x: i32) -> i16 {
    let t = (x as i16).wrapping_mul(-3327);
    ((x - i32::from(t) * i32::from(Q)) >> 16) as i16
}

fn scale(x: i16, montgomery_factor: i16) -> i16 {
    montgomery(i32::from(x) * i32::from(montgomery_factor))
}

fn product(x: i16, y: i16) -> i16 {
    // Restore ordinary representation with R^2 mod q.
    scale(scale(x, y), 1353)
}

fn reduce(x: i16) -> i16 {
    let quotient = (20159 * i32::from(x) + (1 << 25)) >> 26;
    (i32::from(x) - quotient * i32::from(Q)) as i16
}

fn canonical(x: i16) -> u16 {
    let x = reduce(x);
    (x + (Q & (x >> 15))) as u16
}

fn compress(x: u16, d: u32) -> u16 {
    let t = (u64::from(x) << d) + 1664;
    ((t * 20_642_679 >> 36) as u16) & ((1 << d) - 1)
}

fn decompress(y: u16, d: u32) -> u16 {
    ((u32::from(y) * Q as u32 + (1 << (d - 1))) >> d) as u16
}

// Algorithms 9 and 10. Chunk sizes and root indices depend only on the stage.
fn ntt(f: &mut Poly) {
    let mut root = 1;
    for len in [128, 64, 32, 16, 8, 4, 2] {
        for chunk in f.chunks_exact_mut(2 * len) {
            let (lo, hi) = chunk.split_at_mut(len);
            for (a, b) in lo.iter_mut().zip(hi) {
                let t = scale(*b, ZETA[root]);
                *b = reduce(*a - t);
                *a = reduce(*a + t);
            }
            root += 1;
        }
    }
}

fn inv_ntt(f: &mut Poly) {
    let mut root = 127;
    for len in [2, 4, 8, 16, 32, 64, 128] {
        for chunk in f.chunks_exact_mut(2 * len) {
            let (lo, hi) = chunk.split_at_mut(len);
            for (a, b) in lo.iter_mut().zip(hi) {
                let sum = reduce(*a + *b);
                *b = scale(*b - *a, ZETA[root]);
                *a = sum;
            }
            root -= 1;
        }
    }
    // R / 128 = 512.
    for a in f.iter_mut() {
        *a = scale(*a, 512);
    }
}

// Algorithms 11 and 12, accumulating each component of the matrix product.
fn multiply_add(out: &mut Poly, a: &Poly, b: &Poly) {
    for (i, &gamma) in GAMMA.iter().enumerate() {
        let j = 2 * i;
        let constant = product(a[j], b[j]) + scale(product(a[j + 1], b[j + 1]), gamma);
        let linear = product(a[j], b[j + 1]) + product(a[j + 1], b[j]);
        out[j] = reduce(out[j] + constant);
        out[j + 1] = reduce(out[j + 1] + linear);
    }
}

// ByteEncode_d/ByteDecode_d use little-endian bit strings. Width 12 stores
// uncompressed coefficients. Widths 1, 4 and 10 encode quantized values.
fn encode(f: &Poly, d: u32, out: &mut [u8]) {
    debug_assert_eq!(out.len(), N * d as usize / 8);
    let mut bytes = out.iter_mut();
    let (mut acc, mut bits) = (0u32, 0);
    for &x in f.iter() {
        let value = canonical(x);
        let value = if d == 12 { value } else { compress(value, d) };
        acc |= u32::from(value) << bits;
        bits += d;
        while bits >= 8 {
            *bytes.next().unwrap() = acc as u8;
            acc >>= 8;
            bits -= 8;
        }
    }
}

fn decode(bytes: &[u8], d: u32) -> Poly {
    debug_assert_eq!(bytes.len(), N * d as usize / 8);
    let mut f = zero_poly();
    let mut bytes = bytes.iter();
    let (mut acc, mut bits) = (0u32, 0);
    for x in f.iter_mut() {
        while bits < d {
            acc |= u32::from(*bytes.next().unwrap()) << bits;
            bits += 8;
        }
        let value = (acc & ((1 << d) - 1)) as u16;
        *x = if d == 12 { value } else { decompress(value, d) } as i16;
        acc >>= d;
        bits -= d;
    }
    f
}

fn unpack_pair(b: &[u8]) -> [u16; 2] {
    [u16::from(b[0]) | (u16::from(b[1] & 15) << 8), u16::from(b[1] >> 4) | (u16::from(b[2]) << 4)]
}

fn valid_coefficients(bytes: &[u8]) -> bool {
    let mut invalid = 0;
    for chunk in bytes.chunks_exact(3) {
        for x in unpack_pair(chunk) {
            invalid |= (Q as u16 - 1).wrapping_sub(x);
        }
    }
    invalid >> 15 == 0
}

fn sample_ntt(rho: &[u8], col: u8, row: u8) -> Poly {
    let mut shake128 = Sponge::new(168, 0x1f, &[rho, &[col, row]]);
    let mut poly = zero_poly();
    let mut n = 0;
    loop {
        let block = shake128.block::<168>();
        for bytes in block.chunks_exact(3) {
            // Rejection sampling depends exclusively on the public matrix seed.
            for x in unpack_pair(bytes) {
                if x < Q as u16 {
                    poly[n] = x as i16;
                    n += 1;
                    if n == N {
                        return poly;
                    }
                }
            }
        }
    }
}

// PRF_eta and SamplePolyCBD for eta_1 = eta_2 = 2.
fn noise(seed: &[u8], nonce: u8) -> Poly {
    let bytes = shake256::<128>(&[seed, &[nonce]]);
    let mut poly = zero_poly();
    for (&byte, pair) in bytes.iter().zip(poly.chunks_exact_mut(2)) {
        for (i, x) in pair.iter_mut().enumerate() {
            let v = i16::from(byte >> (4 * i));
            *x = (v & 1) + ((v >> 1) & 1) - ((v >> 2) & 1) - ((v >> 3) & 1);
        }
    }
    poly
}

fn noise_ntt(seed: &[u8], i: usize) -> Poly {
    let mut f = noise(seed, i as u8);
    ntt(&mut f);
    f
}

fn pke_keygen(d: &[u8; 32], ek: &mut [u8], sk: &mut [u8]) {
    let seeds = g(d, &[K as u8]);
    let (rho, sigma) = seeds.split_at(32);
    let s: [Poly; K] = std::array::from_fn(|i| noise_ntt(sigma, i));
    for (i, (coeff, dest)) in s.iter().zip(sk.chunks_exact_mut(POLY_BYTES)).enumerate() {
        encode(coeff, 12, dest);
        let mut t = noise_ntt(sigma, K + i);
        for (j, s_j) in s.iter().enumerate() {
            multiply_add(&mut t, &sample_ntt(rho, j as u8, i as u8), s_j);
        }
        encode(&t, 12, &mut ek[POLY_BYTES * i..POLY_BYTES * (i + 1)]);
    }
    ek[PKE_KEY_BYTES..].copy_from_slice(rho);
}

fn pke_encrypt(ek: &[u8], m: &[u8; 32], coins: &[u8], ct: &mut [u8]) {
    let (encoded_t, rho) = ek.split_at(PKE_KEY_BYTES);
    let y: [Poly; K] = std::array::from_fn(|i| noise_ntt(coins, i));
    let mut v = zero_poly();
    for (i, encoded) in encoded_t.chunks_exact(POLY_BYTES).enumerate() {
        let mut u = zero_poly();
        for (j, y_j) in y.iter().enumerate() {
            multiply_add(&mut u, &sample_ntt(rho, i as u8, j as u8), y_j);
        }
        inv_ntt(&mut u);
        let e1 = noise(coins, (K + i) as u8);
        for (x, e) in u.iter_mut().zip(e1.iter()) {
            *x += e;
        }
        encode(&u, 10, &mut ct[320 * i..320 * (i + 1)]);
        multiply_add(&mut v, &decode(encoded, 12), &y[i]);
    }
    inv_ntt(&mut v);
    let e2 = noise(coins, (2 * K) as u8);
    let mu = decode(m, 1);
    for i in 0..N {
        v[i] += e2[i] + mu[i];
    }
    encode(&v, 4, &mut ct[320 * K..]);
}

fn pke_decrypt(sk: &[u8], ct: &[u8]) -> Secret<u8, 32> {
    let mut mask = zero_poly();
    for (encoded_s, encoded_u) in sk.chunks_exact(POLY_BYTES).zip(ct.chunks_exact(320)) {
        let mut u = decode(encoded_u, 10);
        ntt(&mut u);
        multiply_add(&mut mask, &decode(encoded_s, 12), &u);
    }
    inv_ntt(&mut mask);
    let mut v = decode(&ct[320 * K..], 4);
    for i in 0..N {
        v[i] -= mask[i];
    }
    let mut m = Secret([0; 32]);
    encode(&v, 1, &mut m[..]);
    m
}

// Lengths are fixed by the caller. The opaque mask is used for selection
// without exposing its predicate to the optimizer.
fn equal_mask(left: &[u8], right: &[u8]) -> u8 {
    debug_assert_eq!(left.len(), right.len());
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    std::hint::black_box(((u16::from(diff).wrapping_sub(1)) >> 8) as u8)
}

/// Only keygen constructs these. The stored ek and H(ek) cannot be supplied
/// independently, so no untrusted expanded decapsulation keys enter decaps.
pub struct DecapsulationKey(Secret<u8, DK_LEN>);

impl std::fmt::Debug for DecapsulationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DecapsulationKey(REDACTED)")
    }
}

/// Algorithm 16. Both d and z must be fresh, uniform, independent secrets.
pub fn keygen(d: &[u8; 32], z: &[u8; 32]) -> ([u8; EK_LEN], DecapsulationKey) {
    let mut ek = [0; EK_LEN];
    let mut dk = Secret([0; DK_LEN]);
    pke_keygen(d, &mut ek, &mut dk[..PKE_KEY_BYTES]);
    dk[PKE_KEY_BYTES..H_OFFSET].copy_from_slice(&ek);
    dk[H_OFFSET..Z_OFFSET].copy_from_slice(&sha3_256(&ek));
    dk[Z_OFFSET..].copy_from_slice(z);
    (ek, DecapsulationKey(dk))
}

/// Algorithm 17 with the section 7.2 key checks. m must be a fresh uniform secret.
pub fn encaps(ek: &[u8], m: &[u8; 32]) -> Option<([u8; CT_LEN], [u8; 32])> {
    if ek.len() != EK_LEN || !valid_coefficients(&ek[..PKE_KEY_BYTES]) {
        return None;
    }
    let seeds = g(m, &sha3_256(ek));
    let mut ct = [0; CT_LEN];
    pke_encrypt(ek, m, &seeds[32..], &mut ct);
    Some((ct, seeds[..32].try_into().unwrap()))
}

/// Algorithm 18. Only wrong lengths fail explicitly. All other invalid
/// ciphertexts produce the implicit rejection secret J(z || c).
pub fn decaps(key: &DecapsulationKey, ct: &[u8]) -> Option<[u8; 32]> {
    if ct.len() != CT_LEN {
        return None;
    }
    let dk = &key.0;
    let m = pke_decrypt(&dk[..PKE_KEY_BYTES], ct);
    let seeds = g(&m[..], &dk[H_OFFSET..Z_OFFSET]);
    let reject = shake256::<32>(&[&dk[Z_OFFSET..], ct]);
    let mut check = Secret([0; CT_LEN]);
    pke_encrypt(&dk[PKE_KEY_BYTES..H_OFFSET], &m, &seeds[32..], &mut check[..]);
    let mask = equal_mask(&check[..], ct);
    Some(std::array::from_fn(|i| (seeds[i] & mask) | (reject[i] & !mask)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::sha256;

    fn hex<const LEN: usize>(s: &str) -> [u8; LEN] {
        assert_eq!(s.len(), LEN * 2);
        std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
    }

    // NIST ACVP-Server, gen-val/json-files/ML-KEM-keyGen-FIPS203/internalProjection.json
    // vsId 42, tgId 2, tcId 26 and 27. Hash the entire encoded keys to keep the KAT small.
    #[test]
    fn acvp_keygen() {
        for (d, z, ek_hash, dk_hash) in [
            (
                "662f991d44c84d2580dd89393968ec2ddd33b905195c3596ec5293cd714f78cb",
                "c843f5583d31b7593c28859da3a127764d124352b6a7cc5b87d74ffc22894e05",
                "1d36fae0368a910719b0a7f18524d0c4d4bad9f531a6b83d1b61ad2c37e1b165",
                "c9080ab64d442e821563837d4212f611ee0f7cdeca271e7f9623a4c7dd2c5a6a",
            ),
            (
                "114f6e375c8201cc037e3ce2d216cf42f6a7735c4658375fe5ac3c697d487073",
                "2c8bf6441a8488118b48fe0c8ec4bd4cd0d10f69642d41089488bbe5948d1402",
                "eed5e021198e42d9377bdea151e5058aa6bde31175434d011405f915e6d2015e",
                "cb323f4adfbd38964ad902f6870a79994015a1ef9eeb06c590b138a48ceaa530",
            ),
        ] {
            let (ek, dk) = keygen(&hex(d), &hex(z));
            assert_eq!(sha256(&ek), hex(ek_hash));
            assert_eq!(sha256(&dk.0[..]), hex(dk_hash));
        }
    }

    // NIST ACVP-Server, gen-val/json-files/ML-KEM-encapDecap-FIPS203/internalProjection.json
    // vsId 42, tgId 2, tcId 26. The expanded dk contains the entire ek.
    #[test]
    fn acvp_encaps_and_decaps() {
        let dk = DecapsulationKey(Secret(hex(concat!(
            "ec8c18471609dc874bee7a2d100762361a2cf7b5b0944339cfd24550b89cd3c35d5c57116bbb0b9ae272e2116719eb0d",
            "618257d5145041447ef464729559c745c28bedb58a2f850c4f3740b9633c06298656c135e6180942fa0f249a6b3a69a4",
            "d54469a8d3bea5e7a4b739bcf9d62cb2b0631845a1bc742fb4b7024544b70c409aa8b9a774b31577eb6d3f893906b29a",
            "7066539efa5c83cc7863642d8cc5a8b361334ad2c48fa120a5573ae666cf7cd22a5b52bdc8d4c5299a6eacf0ae56989d",
            "78f6c9531447e4f81534db7123953ef89ac5a47370a8f175ff0709233998ca9926525662bc341368e94bf3288a660499",
            "81094b76abac3c73a699e2bba2e79dd0c38790454d20f33d59ec45f7db10b7db9c9af23cb155165e3b90b0275190aaa1",
            "e91caae60c4c95b099fe184e832acd20c64782a09435893fd18414b0e96f1d486780330bb0d7a1f4e0b24c911077ea1f",
            "ea924fe466aaa6b420a2e34f561b1d31b255155bc75b1c6a00db43921c8446d7a3b387c6f50241bc4ba36e1020e920ac",
            "64b6a51012a6a01c302f227452316f44a7c96c06c3b49c97168c8c2a71bc54da0faf1509daf865bc919b9e86cbc00279",
            "7389abec1b477fc20ec0201f3b6ab879e36077f818ca44537a3a181a873302b6c75a18a97f9943eb3148517776f47595",
            "82c42ce05a251164b78ba5001c3b22d3e8276ad40b82418110066d538866a5648e4337913617111fe8b97b50004b1bba",
            "7c72073fb72404b38e34356154c314bb99020f2b0a1ff4a4ac26ade2681895f3127dc1b2fbe810faf97708c58df22c67",
            "a50cc48bfb681ba33e56fc5bcafc652d8909c503c7891ab5f74471ae3b049bc85614245350f9878ce626205bc2d64bb0",
            "30509941281ed93a2171a5462d6b063650ce35c062011914f958253eccaa59c51139ec26acf827dfb35921211ac59c8b",
            "629806e42c7acf202827d556c2c75b8fdb3fc2d17e1a3967e50b9c61978b1233be588599f84b9349ec166e5b11d879c7",
            "f343a177295308c3318f9a504591a65c9a91ba7c94878c0e8a591b4516cc633bb254168bd44a911f96c5c1c199105691",
            "ea06967c3c844a278dde504c64513691a8c48c15a0d56a8b38846f0fd372e3706986ab78da4262a53198b1825e59136d",
            "679941bdc548b6c8cbd064a858132bb50786bb7a833799bce85911df9783d6b773b0a9b40b5bb1ea762664a94ba64b04",
            "98f0b065f81a68db81f6109a607bb288d1ae1a043cac412a367194b38c944ca85c988324e96a08e5fb8e55a9820a8687",
            "c7a754d122c057c76088d5be59f1c7ce45bee040692bd80d9356b44a891670d917aa079bccf8beba71be09c166de8337",
            "e7a310e6d930670a58b7c165b1b5503b70b72510bab64325a8d6259a972e85f08e8b829dd06209ca9685f2ba64b5a6cf",
            "b114ab232280dd1249f2703fad0b7b72c14652876a07881e38cc008eb6695337ce39f4b7a187b5dceb4f425536dc0a00",
            "d4a0c081788acc7a0c97a7a8ab58796ba81f3e3745a586583f33292922cd3b86533b736ec0a9791ee840b5208698b2a4",
            "f7c992bf6b21d2c69c248b40b9fc0a408424c2b1686a80a370ba0a5b26b81b3195a0450daa7b20228bca80d64ff24497",
            "018a1fc1e2bd2c86099ca1558111661dfc88832419cbeb09e5353c0d210fe7b8460807938f694247b9ab59f302410884",
            "8586ad27e376fc4abca36a300463015b470e819abd6da451a00ca1a4ca85fdab1c348b0640c03f64225e475957e515c2",
            "091c4c7b7c0307662a734cc9c39a6dbf3085a7a671cbc45e4124560d4b9acef99bcbf4364fb59ef725bf7e68c41cc52d",
            "df788ab70c08bcb8723442484bdb4ead3863a3ccc385c83d466aac1920a825c1208384059fac353516cd259cba5bb13f",
            "8052ca89c4c8cf032906442d623c3fad02112a176576dc0af3c2b0f52cb33d69178d09ceba52a641c87b21338c66f1b0",
            "f8c7a39ce46a4c33047f0a5d0f34b3857461dc073e3b4c8e73e453c8e09f9c2b283d349e304c8d1f4a73b45026b8477e",
            "217a0ba28669410b913928ccdb03aefd0c8b4ae5c8c4165e1802c334d68f53f5bfd86aa1ef432e83b8ab34157a27e782",
            "37c81ba70c8ed21827fe2849c5271f443218b112b4fec66095b74a64cba9a9c07713fcc646025787182d03589e209a5e",
            "b671833bea59f6493fa4643393e34579e88aed44c5bb77c9fd6b8f4e214227f825f8e22135530d94c19ec309509da094",
            "f9b3a9272117617132d0f16c7d78bb56145b3bd26be33ac68379a4ef81bf348bc6f4f9178c4a85411b5cebcc02de10c0",
            "db133b2b64c96154b4ce48bb77acb130f3005f90810e4a8c02ca81a9178a19d81cd3a120920088b18322962980a0c376",
            "7d49a5b29313e8c65875675774f5b34c2a2a03ac2ab11595eae43e1d2c3d5fc753da454cfbca3601aba7a130cff84a6e",
            "a82526fda8c2e267a39e054ce43167e3b7a90b6088646c786e0a3c0d4a4e0d24279ca857f0539ede0a2536acbd1fe25d",
            "b105a174babb2f5b462ef05b4b61818db60d261a95737b0659c376d2589f787a1f5187cea0d44578192829ac8cb9089d",
            "d5d95e03388e86600294869a88b8583c49c3013a7a9012997aa31441409a64c611541c3e70b55d28fa83dd4b6d02ab33",
            "14724fb2b60b38f5cdb6f647ec067c80697b8bf1b7f0ab8753919d90b24966497d2e46b6952966cfbca43296ba4ed215",
            "14f991aef705a39a02efe86d1dc547622c48176716565036ff54923758218ec0872fa0643382a3fe5392cb326b47bcc1",
            "3d5a16956c93330b44f4345314b5c80adc00e3427ba3a62b39e5579781591f71925c7bbe246a0aae119b1865751feb27",
            "d280bd316013002496b9f7929869b308f76cc5590a96f54bb0dac28a323831a251b2e65da3415272e91bb03453b71275",
            "beec997318b08c327248208a9d7ba3d8e94d5f31c1f4f0476dc48ad5473fb6662243d71c9939926d6783f774bd723718",
            "8b0b585b4315fa209b2e78980ff8586372cb926a0ed97a018ad1c3e0820abbb05d97e6cf7f42b160d874e27037163a62",
            "9d2b1e84851cee2793720113faf8b79fa3abf232448b71cba6e931120bceaa1363fb678985a20802bc6fb5a2c846ba1c",
            "404cbe0a1b9da6c482b00a288df11d47c906aec63281b170e775bc7555a50f49c8cae3698bb372a447242ac22a836cc4",
            "519b7b53ba1ec02b583a4320f39a4ee2ac80da994e989c8c88891c22c720c2e700d8a43d859a1c302b58ba31a8c0e0ab",
            "cbbbb57626cb6aea0f9898c3d99d7754bdaea7c07b21f23b899db09539e4a021d7ef48fafe8f4f5474ae061854365a74",
            "f77ad660ba035579f8b7eb8a8013723a27d19cdf986c3953296f79b4f0d0189967c112bdd6a5a44eb38ecf404dd3b8ac",
        ))));
        let m = hex("e6fdbf2bfa64beeac0fc8b546bdf79004a222e0aa372258f1f403246603258de");
        let k = hex("35ef26ba6059871449db4367b76aac203869e75362f6e6af7864af6e0de22c88");
        let ek = &dk.0[PKE_KEY_BYTES..H_OFFSET];
        let (mut c, ss) = encaps(ek, &m).unwrap();
        assert_eq!(ss, k);
        assert_eq!(sha256(&c), hex("bae62bf4f1e6fbdab0942c3fba15d785e21b7eec37d82ed4bfce24baddc91a70"));
        assert_eq!(decaps(&dk, &c), Some(k));

        // Replace the first ciphertext byte and check J(z || c) independently.
        c[0] = 1;
        assert_eq!(decaps(&dk, &c), Some(hex("8964788d314f72ce057c2aa753c8a3acfa5fffda180659715804777dcf5739fc")));
    }

    #[test]
    fn round_trip_and_input_checks() {
        let (mut ek, dk) = keygen(&[1; 32], &[2; 32]);
        let m = [3; 32];
        let (mut ct, ss) = encaps(&ek, &m).unwrap();
        assert_eq!(encaps(&ek, &m), Some((ct, ss)));
        assert_eq!(decaps(&dk, &ct), Some(ss));
        assert!(decaps(&dk, &ct[..CT_LEN - 1]).is_none());
        assert!(decaps(&dk, &[0; CT_LEN + 1]).is_none());
        ct[CT_LEN - 1] ^= 1;
        let reject = decaps(&dk, &ct).unwrap();
        assert_ne!(reject, ss);
        assert_eq!(decaps(&dk, &ct), Some(reject));

        assert!(encaps(&ek[..EK_LEN - 1], &m).is_none());
        assert!(encaps(&[0; EK_LEN + 1], &m).is_none());
        // The last packed 12-bit coefficient must also be strictly below q.
        ek[PKE_KEY_BYTES - 2] = (ek[PKE_KEY_BYTES - 2] & 15) | ((Q as u8) << 4);
        ek[PKE_KEY_BYTES - 1] = (Q >> 4) as u8;
        assert!(encaps(&ek, &m).is_none());
    }

    #[test]
    fn compression_matches_rounding() {
        for d in [1, 4, 10] {
            for x in 0..Q as u16 {
                let rounded = ((u32::from(x) << d) + 1664) / Q as u32;
                assert_eq!(compress(x, d), rounded as u16 & ((1 << d) - 1));
            }
        }
    }
}

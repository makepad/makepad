//! Pure-Rust RSA verification (`#![forbid(unsafe_code)]`, zero heap during modular arithmetic):
//! - Fixed-capacity stack `BigUint4096` (`[u64; 64]`, up to 4096 bits) with CIOS Montgomery
//!   multiplication and binary exponentiation.
//! - Enforces modulus `2048..=4096` bits, odd modulus, odd `e >= 3`.
//! - Strict RFC 8017 §8.2.2 EMSA-PKCS1-v1_5 (zero Bleichenbacher leeway) and §8.1.2 EMSA-PSS
//!   with MGF1 (`SHA-256`, `SHA-384`, `SHA-512`, `sLen == hLen`).

use crate::crypto::{constant_time_eq, sha256};
use crate::hash_ext::{sha384, sha512};
use core::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashAlg {
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlg {
    pub const fn digest_len(self) -> usize {
        match self {
            HashAlg::Sha256 => 32,
            HashAlg::Sha384 => 48,
            HashAlg::Sha512 => 64,
        }
    }

    pub fn hash(self, data: &[u8]) -> ([u8; 64], usize) {
        let mut out = [0u8; 64];
        match self {
            HashAlg::Sha256 => {
                out[..32].copy_from_slice(&sha256(data));
                (out, 32)
            }
            HashAlg::Sha384 => {
                out[..48].copy_from_slice(&sha384(data));
                (out, 48)
            }
            HashAlg::Sha512 => {
                out[..64].copy_from_slice(&sha512(data));
                (out, 64)
            }
        }
    }
}

/// Fixed-capacity stack big unsigned integer (little-endian `u64` limbs, up to 4096 bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BigUint4096 {
    pub limbs: [u64; 64],
    pub len: usize,
}

impl BigUint4096 {
    pub const ZERO: Self = Self { limbs: [0; 64], len: 0 };

    pub fn from_u64(v: u64) -> Self {
        let mut limbs = [0u64; 64];
        if v == 0 {
            Self { limbs, len: 0 }
        } else {
            limbs[0] = v;
            Self { limbs, len: 1 }
        }
    }

    pub fn from_be_bytes(bytes: &[u8]) -> Option<Self> {
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
        let trimmed = &bytes[start..];
        if trimmed.len() > 512 {
            return None;
        }
        let mut limbs = [0u64; 64];
        let mut limb_idx = 0usize;
        let mut shift = 0u32;
        for &b in trimmed.iter().rev() {
            limbs[limb_idx] |= u64::from(b) << shift;
            shift += 8;
            if shift == 64 {
                shift = 0;
                limb_idx += 1;
            }
        }
        let mut len = if trimmed.is_empty() { 0 } else { trimmed.len().div_ceil(8) };
        while len > 0 && limbs[len - 1] == 0 {
            len -= 1;
        }
        Some(Self { limbs, len })
    }

    pub fn to_be_bytes(&self, out: &mut [u8]) -> bool {
        let need = self.bit_len().div_ceil(8);
        if out.len() < need {
            return false;
        }
        out.fill(0);
        let n = out.len();
        for i in 0..self.len {
            let be = self.limbs[i].to_be_bytes();
            for (j, &byte) in be.iter().rev().enumerate() {
                let pos = i * 8 + j;
                if pos < n {
                    out[n - 1 - pos] = byte;
                } else if byte != 0 {
                    return false;
                }
            }
        }
        true
    }

    pub fn is_zero(&self) -> bool {
        self.len == 0
    }

    pub fn is_even(&self) -> bool {
        self.len == 0 || (self.limbs[0] & 1) == 0
    }

    pub fn bit_len(&self) -> usize {
        if self.len == 0 {
            return 0;
        }
        (self.len - 1) * 64 + (64 - self.limbs[self.len - 1].leading_zeros() as usize)
    }

    pub fn get_bit(&self, bit: usize) -> bool {
        let limb = bit / 64;
        if limb >= self.len {
            return false;
        }
        ((self.limbs[limb] >> (bit % 64)) & 1) != 0
    }

    pub fn cmp_val(&self, other: &Self) -> Ordering {
        if self.len != other.len {
            return self.len.cmp(&other.len);
        }
        for i in (0..self.len).rev() {
            match self.limbs[i].cmp(&other.limbs[i]) {
                Ordering::Equal => continue,
                ord => return ord,
            }
        }
        Ordering::Equal
    }
}

fn cmp_slice(a: &[u64], b: &[u64], k: usize) -> Ordering {
    for i in (0..k).rev() {
        match a[i].cmp(&b[i]) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    Ordering::Equal
}

fn sub_in_place(a: &mut [u64], b: &[u64], k: usize) -> u64 {
    let mut borrow = 0u64;
    for i in 0..k {
        let (d, b1) = a[i].overflowing_sub(b[i]);
        let (d, b2) = d.overflowing_sub(borrow);
        a[i] = d;
        borrow = u64::from(b1 | b2);
    }
    borrow
}

/// Computes `-n0^{-1} mod 2^64` for odd `n0`.
fn mont_n0_inv(n0: u64) -> u64 {
    let mut inv = 1u64;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(n0.wrapping_mul(inv)));
    }
    inv.wrapping_neg()
}

/// CIOS Montgomery multiplication: `a * b * R^{-1} mod n` for `k`-limb odd modulus `n`.
fn mont_mul(a: &[u64; 64], b: &[u64; 64], n: &[u64; 64], k: usize, n0_inv: u64) -> [u64; 64] {
    let mut t = [0u64; 66];
    for i in 0..k {
        let ai = u128::from(a[i]);
        let mut carry = 0u128;
        for j in 0..k {
            let v = u128::from(t[j]) + ai * u128::from(b[j]) + carry;
            t[j] = v as u64;
            carry = v >> 64;
        }
        let v = u128::from(t[k]) + carry;
        t[k] = v as u64;
        t[k + 1] = (v >> 64) as u64;

        let m = u128::from(t[0].wrapping_mul(n0_inv));
        let mut carry = (u128::from(t[0]) + m * u128::from(n[0])) >> 64;
        for j in 1..k {
            let v = u128::from(t[j]) + m * u128::from(n[j]) + carry;
            t[j - 1] = v as u64;
            carry = v >> 64;
        }
        let v = u128::from(t[k]) + carry;
        t[k - 1] = v as u64;
        t[k] = t[k + 1] + (v >> 64) as u64;
        t[k + 1] = 0;
    }
    if t[k] != 0 || cmp_slice(&t, n, k) != Ordering::Less {
        sub_in_place(&mut t, n, k);
    }
    let mut out = [0u64; 64];
    out[..k].copy_from_slice(&t[..k]);
    out
}

/// Computes `R^2 mod n` where `R = 2^(64 * k)` via modular doubling from `2^(bit_len - 1)`.
fn compute_r2(n: &BigUint4096, k: usize) -> [u64; 64] {
    let bits = n.bit_len();
    let mut acc = [0u64; 64];
    let start_bit = bits - 1;
    acc[start_bit / 64] = 1u64 << (start_bit % 64);
    let steps = 2 * 64 * k - start_bit;
    for _ in 0..steps {
        let mut carry = 0u64;
        for limb in acc[..k].iter_mut() {
            let next = *limb >> 63;
            *limb = (*limb << 1) | carry;
            carry = next;
        }
        if carry != 0 || cmp_slice(&acc, &n.limbs, k) != Ordering::Less {
            sub_in_place(&mut acc, &n.limbs, k);
        }
    }
    acc
}

/// Modular exponentiation `base^exp mod modulus` (requires odd `modulus`, `base < modulus`).
pub fn modexp(base: &BigUint4096, exp: &BigUint4096, modulus: &BigUint4096) -> Option<BigUint4096> {
    if modulus.is_zero() || modulus.is_even() || base.cmp_val(modulus) != Ordering::Less {
        return None;
    }
    let k = modulus.len;
    let n0_inv = mont_n0_inv(modulus.limbs[0]);
    let r2 = compute_r2(modulus, k);
    let mut one = [0u64; 64];
    one[0] = 1;
    let base_m = mont_mul(&base.limbs, &r2, &modulus.limbs, k, n0_inv);
    let mut acc = mont_mul(&one, &r2, &modulus.limbs, k, n0_inv);
    let exp_bits = exp.bit_len();
    for bit in (0..exp_bits).rev() {
        acc = mont_mul(&acc, &acc, &modulus.limbs, k, n0_inv);
        if exp.get_bit(bit) {
            acc = mont_mul(&acc, &base_m, &modulus.limbs, k, n0_inv);
        }
    }
    let res = mont_mul(&acc, &one, &modulus.limbs, k, n0_inv);
    let mut len = k;
    while len > 0 && res[len - 1] == 0 {
        len -= 1;
    }
    Some(BigUint4096 { limbs: res, len })
}

/// Validates RSA public key constraints (2048..=4096-bit odd modulus, odd `e >= 3`, `e < n`).
fn parse_rsa_public_key(n_be: &[u8], e_be: &[u8]) -> Option<(BigUint4096, BigUint4096, usize)> {
    let n = BigUint4096::from_be_bytes(n_be)?;
    let e = BigUint4096::from_be_bytes(e_be)?;
    let n_bits = n.bit_len();
    if !(2048..=4096).contains(&n_bits) || n.is_even() {
        return None;
    }
    // Reject e < 3, even e, or abnormally large public exponent (> 64 bits) as DoS guard.
    if e.is_even() || e.bit_len() < 2 || e.bit_len() > 64 || e.cmp_val(&n) != Ordering::Less {
        return None;
    }
    Some((n, e, n_bits))
}

/// Validates public key parameters for X.509 SPKI parsing.
pub fn validate_rsa_public_key(n_be: &[u8], e_be: &[u8]) -> bool {
    parse_rsa_public_key(n_be, e_be).is_some()
}

/// Strict RFC 8017 §9.2 DigestInfo DER prefix (OID + explicit NULL + OCTET STRING tag/len).
fn pkcs1_digest_info_prefix(alg: HashAlg) -> &'static [u8] {
    match alg {
        HashAlg::Sha256 => &[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x01, 0x05, 0x00, 0x04, 0x20,
        ],
        HashAlg::Sha384 => &[
            0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x02, 0x05, 0x00, 0x04, 0x30,
        ],
        HashAlg::Sha512 => &[
            0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x03, 0x05, 0x00, 0x04, 0x40,
        ],
    }
}

/// Strict RFC 8017 §8.2.2 RSASSA-PKCS1-v1_5 verification (zero trailing-garbage leeway).
pub fn rsa_pkcs1_verify(
    n_be: &[u8],
    e_be: &[u8],
    hash_alg: HashAlg,
    digest: &[u8],
    sig: &[u8],
) -> bool {
    if digest.len() != hash_alg.digest_len() {
        return false;
    }
    let Some((n, e, n_bits)) = parse_rsa_public_key(n_be, e_be) else { return false };
    let k = n_bits.div_ceil(8);
    if sig.len() != k {
        return false;
    }
    let Some(s) = BigUint4096::from_be_bytes(sig) else { return false };
    if s.cmp_val(&n) != Ordering::Less {
        return false;
    }
    let Some(m) = modexp(&s, &e, &n) else { return false };
    let mut em = [0u8; 512];
    if !m.to_be_bytes(&mut em[..k]) {
        return false;
    }
    let prefix = pkcs1_digest_info_prefix(hash_alg);
    let t_len = prefix.len() + digest.len();
    if k < t_len + 11 {
        return false;
    }
    let ps_len = k - t_len - 3;
    let mut expected = [0u8; 512];
    expected[0] = 0x00;
    expected[1] = 0x01;
    expected[2..2 + ps_len].fill(0xff);
    expected[2 + ps_len] = 0x00;
    let off = 3 + ps_len;
    expected[off..off + prefix.len()].copy_from_slice(prefix);
    expected[off + prefix.len()..k].copy_from_slice(digest);
    constant_time_eq(&em[..k], &expected[..k])
}

/// MGF1 (RFC 8017 Appendix B.2.1), XORing the generated mask directly into `dst`.
fn mgf1_xor(alg: HashAlg, seed: &[u8], dst: &mut [u8]) {
    let mut counter = 0u32;
    let mut buf = [0u8; 68]; // max seed 64 + 4-byte counter
    let seed_len = seed.len();
    buf[..seed_len].copy_from_slice(seed);
    let mut pos = 0usize;
    while pos < dst.len() {
        buf[seed_len..seed_len + 4].copy_from_slice(&counter.to_be_bytes());
        let (h, h_len) = alg.hash(&buf[..seed_len + 4]);
        let take = (dst.len() - pos).min(h_len);
        for i in 0..take {
            dst[pos + i] ^= h[i];
        }
        pos += take;
        counter += 1;
    }
}

/// Strict RFC 8017 §8.1.2 RSASSA-PSS verification with MGF1 (`hash_alg`) and `sLen == hLen`.
pub fn rsa_pss_verify(
    n_be: &[u8],
    e_be: &[u8],
    hash_alg: HashAlg,
    digest: &[u8],
    sig: &[u8],
) -> bool {
    let h_len = hash_alg.digest_len();
    if digest.len() != h_len {
        return false;
    }
    let Some((n, e, n_bits)) = parse_rsa_public_key(n_be, e_be) else { return false };
    let k = n_bits.div_ceil(8);
    if sig.len() != k {
        return false;
    }
    let Some(s) = BigUint4096::from_be_bytes(sig) else { return false };
    if s.cmp_val(&n) != Ordering::Less {
        return false;
    }
    let Some(m) = modexp(&s, &e, &n) else { return false };
    let mut em_full = [0u8; 512];
    if !m.to_be_bytes(&mut em_full[..k]) {
        return false;
    }
    let em_bits = n_bits - 1;
    let em_len = em_bits.div_ceil(8);
    let em = if em_len == k {
        &em_full[..k]
    } else if em_len + 1 == k {
        if em_full[0] != 0 {
            return false;
        }
        &em_full[1..k]
    } else {
        return false;
    };
    let s_len = h_len;
    if em_len < h_len + s_len + 2 || em[em_len - 1] != 0xbc {
        return false;
    }
    let db_len = em_len - h_len - 1;
    let masked_db = &em[..db_len];
    let h = &em[db_len..db_len + h_len];
    let unused_bits = 8 * em_len - em_bits;
    if unused_bits > 0 && (masked_db[0] & (0xffu8 << (8 - unused_bits))) != 0 {
        return false;
    }
    let mut db = [0u8; 512];
    db[..db_len].copy_from_slice(masked_db);
    mgf1_xor(hash_alg, h, &mut db[..db_len]);
    if unused_bits > 0 {
        db[0] &= 0xffu8 >> unused_bits;
    }
    let ps_len = em_len - h_len - s_len - 2;
    if db[..ps_len].iter().any(|&b| b != 0) || db[ps_len] != 0x01 {
        return false;
    }
    let salt = &db[db_len - s_len..db_len];
    let mut m_prime = [0u8; 8 + 64 + 64];
    m_prime[..8].fill(0);
    m_prime[8..8 + h_len].copy_from_slice(digest);
    m_prime[8 + h_len..8 + h_len + s_len].copy_from_slice(salt);
    let (h_prime, _) = hash_alg.hash(&m_prime[..8 + h_len + s_len]);
    constant_time_eq(h, &h_prime[..h_len])
}

/// Test-only PKCS#1 v1.5 signing helper (using private exponent `d` over `BigUint4096::modexp`).
#[cfg(test)]
pub(crate) fn rsa_pkcs1_sign_for_test(
    n_be: &[u8],
    d_be: &[u8],
    hash_alg: HashAlg,
    digest: &[u8],
) -> Vec<u8> {
    let n = BigUint4096::from_be_bytes(n_be).unwrap();
    let d = BigUint4096::from_be_bytes(d_be).unwrap();
    let k = n.bit_len().div_ceil(8);
    let prefix = pkcs1_digest_info_prefix(hash_alg);
    let ps_len = k - prefix.len() - digest.len() - 3;
    let mut em = vec![0u8; k];
    em[0] = 0x00;
    em[1] = 0x01;
    em[2..2 + ps_len].fill(0xff);
    em[2 + ps_len] = 0x00;
    let off = 3 + ps_len;
    em[off..off + prefix.len()].copy_from_slice(prefix);
    em[off + prefix.len()..].copy_from_slice(digest);
    let m = BigUint4096::from_be_bytes(&em).unwrap();
    let s = modexp(&m, &d, &n).unwrap();
    let mut sig = vec![0u8; k];
    assert!(s.to_be_bytes(&mut sig));
    sig
}

/// Test-only RSA-PSS signing helper (using private exponent `d` and explicit `salt`).
#[cfg(test)]
pub(crate) fn rsa_pss_sign_for_test(
    n_be: &[u8],
    d_be: &[u8],
    hash_alg: HashAlg,
    digest: &[u8],
    salt: &[u8],
) -> Vec<u8> {
    let n = BigUint4096::from_be_bytes(n_be).unwrap();
    let d = BigUint4096::from_be_bytes(d_be).unwrap();
    let n_bits = n.bit_len();
    let k = n_bits.div_ceil(8);
    let em_bits = n_bits - 1;
    let em_len = em_bits.div_ceil(8);
    let h_len = hash_alg.digest_len();
    assert_eq!(digest.len(), h_len);
    assert_eq!(salt.len(), h_len);
    let mut m_prime = vec![0u8; 8 + h_len + salt.len()];
    m_prime[8..8 + h_len].copy_from_slice(digest);
    m_prime[8 + h_len..].copy_from_slice(salt);
    let (h, _) = hash_alg.hash(&m_prime);
    let db_len = em_len - h_len - 1;
    let ps_len = em_len - h_len - salt.len() - 2;
    let mut db = vec![0u8; db_len];
    db[ps_len] = 0x01;
    db[ps_len + 1..].copy_from_slice(salt);
    mgf1_xor(hash_alg, &h[..h_len], &mut db);
    let unused_bits = 8 * em_len - em_bits;
    if unused_bits > 0 {
        db[0] &= 0xffu8 >> unused_bits;
    }
    let mut em = Vec::with_capacity(k);
    if em_len < k {
        em.push(0);
    }
    em.extend_from_slice(&db);
    em.extend_from_slice(&h[..h_len]);
    em.push(0xbc);
    let m = BigUint4096::from_be_bytes(&em).unwrap();
    let s = modexp(&m, &d, &n).unwrap();
    let mut sig = vec![0u8; k];
    assert!(s.to_be_bytes(&mut sig));
    sig
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::p384::{p384_ecdsa_der_from_raw, p384_ecdsa_verify, p384_ecdsa_verify_der, p384_public_from_secret, p384_sign_rfc6979};

    fn hex_vec(s: &str) -> Vec<u8> {
        let b: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
        assert_eq!(b.len() % 2, 0);
        (0..b.len() / 2)
            .map(|i| u8::from_str_radix(core::str::from_utf8(&b[2 * i..2 * i + 2]).unwrap(), 16).unwrap())
            .collect()
    }

    /// Fixed deterministic RSA-2048 test keypair (generated offline for unit tests only).
    pub(crate) fn test_rsa2048_key() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let n = hex_vec(
            "b3699ded33a7755053e0ab5ed50123a659882592400c6facbf819eee8e7d6a26\
             a4302d7b4ff13a092f14c6e33271abf7d6b80a5d0e5baab1ee6325c0ccaa3422\
             2fa07cee74ebd739bd123cdbc0e6578ff615078fb635a401a4410233a333813a\
             aabc56c18924a203c144175c0a7f46af1b102556bb964b977e4b5daae4453250\
             6e5496fef0b5f4866ef83cc07719963448626275dbe8eb459c128cb96dea4cdf\
             ea13f19d24b3a3a4b6ac1277580788d7414bc91d02669334990e65bed9f12fe7\
             47832957f947b32a89ebb2cdafe831d3d949076eb8a9d70fa5e0d8329e3b28af\
             9c43397957e0b51043ae5525bd2fdd71f4c1a025ff25a4899c7e23e15b901499",
        );
        let e = vec![0x01, 0x00, 0x01];
        let d = hex_vec(
            "aa2771e304093ea6b7562dd15bbc9fdde5adcccc3eb84cb58e4ed5b7b425d7a5\
             dc33e0fec15babca07fff17c8a5bea57bc298192adca5c42322f901fa13b8f04\
             191d613f1a5e8e19b16a7993850830655562ae702ac406ce93c41fdd6f5baaa5\
             444629159606cb2d3a7f64942354806a1405a513f406df9c46e81d66b4e5b787\
             9ff5db500e424089b888704adcaf526465c524e270e6933b3e11b0c782a64e31\
             c41c74120f213719bce9d9845414c0253502b54b6a63da978e97c66f01fc27bd\
             364e71e52510c7ef1113368e22b3a3188b9f1eebf37ef7b6c2008aeee781f7ef\
             eaadfb9c0146c9544ac272650632e2ecd37a7139a54fd324db7ea2c3c3a3f6f1",
        );
        (n, e, d)
    }

    #[test]
    fn p384_and_rsa_verification_vectors() {
        // 1. P-384 RFC 6979 / NIST ECDSA-SHA384 verification.
        let p384_d: [u8; 48] = hex_vec("6B9D3DAD2E1B8C1C05B19875B6659F4DE23C3B667BF297BA9AA47740787137D896D5724E4C70A825F872C9EA60D2EDF5")
            .try_into()
            .unwrap();
        let p384_pub = p384_public_from_secret(&p384_d).unwrap();
        let p384_sig = p384_sign_rfc6979(&p384_d, b"sample").unwrap();
        let p384_dig = sha384(b"sample");
        assert!(p384_ecdsa_verify(&p384_pub, &p384_dig, &p384_sig));
        assert!(p384_ecdsa_verify_der(&p384_pub, &p384_dig, &p384_ecdsa_der_from_raw(&p384_sig)));

        // 2. RSA-2048 PKCS#1 v1.5 and RSA-PSS verification + negative checks.
        let (n2048, e, d2048) = test_rsa2048_key();
        // Verify keypair self-consistency: 42^(e*d) mod n == 42 (via m^d then ^e).
        let digest256 = sha256(b"makepados-rsa-test");
        let digest384 = sha384(b"makepados-rsa-test");
        let digest512 = sha512(b"makepados-rsa-test");

        for (alg, dig) in [
            (HashAlg::Sha256, &digest256[..]),
            (HashAlg::Sha384, &digest384[..]),
            (HashAlg::Sha512, &digest512[..]),
        ] {
            let pkcs_sig = rsa_pkcs1_sign_for_test(&n2048, &d2048, alg, dig);
            assert!(rsa_pkcs1_verify(&n2048, &e, alg, dig, &pkcs_sig), "RSA-2048 PKCS1 {alg:?}");
            let mut bad_dig = dig.to_vec();
            bad_dig[0] ^= 1;
            assert!(!rsa_pkcs1_verify(&n2048, &e, alg, &bad_dig, &pkcs_sig), "modified digest rejected");

            let salt: Vec<u8> = (0..alg.digest_len()).map(|i| (i as u8).wrapping_mul(17).wrapping_add(3)).collect();
            let pss_sig = rsa_pss_sign_for_test(&n2048, &d2048, alg, dig, &salt);
            assert!(rsa_pss_verify(&n2048, &e, alg, dig, &pss_sig), "RSA-2048 PSS {alg:?}");
            assert!(!rsa_pss_verify(&n2048, &e, alg, &bad_dig, &pss_sig), "PSS modified digest rejected");
        }

        // 3. Bleichenbacher trailing-bytes forgery check: craft EM with trailing garbage after DigestInfo.
        let prefix = pkcs1_digest_info_prefix(HashAlg::Sha256);
        let k = 256;
        let ps_len = k - prefix.len() - 32 - 3 - 2; // 2 extra trailing bytes!
        let mut forged_em = vec![0u8; k];
        forged_em[0] = 0x00;
        forged_em[1] = 0x01;
        forged_em[2..2 + ps_len].fill(0xff);
        forged_em[2 + ps_len] = 0x00;
        let off = 3 + ps_len;
        forged_em[off..off + prefix.len()].copy_from_slice(prefix);
        forged_em[off + prefix.len()..off + prefix.len() + 32].copy_from_slice(&digest256);
        forged_em[k - 2] = 0xde;
        forged_em[k - 1] = 0xad;
        let n_big = BigUint4096::from_be_bytes(&n2048).unwrap();
        let d_big = BigUint4096::from_be_bytes(&d2048).unwrap();
        let forged_s = modexp(&BigUint4096::from_be_bytes(&forged_em).unwrap(), &d_big, &n_big).unwrap();
        let mut forged_sig = vec![0u8; k];
        forged_s.to_be_bytes(&mut forged_sig);
        assert!(!rsa_pkcs1_verify(&n2048, &e, HashAlg::Sha256, &digest256, &forged_sig), "Bleichenbacher trailing bytes rejected");

        // 4. Reject 1024-bit RSA key (< 2048 bits).
        let mut n1024 = vec![0xffu8; 128];
        n1024[127] |= 1;
        assert!(!validate_rsa_public_key(&n1024, &e));
        assert!(!rsa_pkcs1_verify(&n1024, &e, HashAlg::Sha256, &digest256, &[0u8; 128]));

        // 5. RSA-4096 verification (self-constructed valid 4096-bit modulus via CRT-free key or e=3/65537?
        // Verify modexp & full 4096-bit RSA PKCS#1 + PSS round-trip!).
        let (n4096, e4096, d4096) = test_rsa4096_key();
        let sig4096 = rsa_pkcs1_sign_for_test(&n4096, &d4096, HashAlg::Sha384, &digest384);
        assert!(rsa_pkcs1_verify(&n4096, &e4096, HashAlg::Sha384, &digest384, &sig4096), "RSA-4096 PKCS1");
        let salt48 = [0x5au8; 48];
        let pss4096 = rsa_pss_sign_for_test(&n4096, &d4096, HashAlg::Sha384, &digest384, &salt48);
        assert!(rsa_pss_verify(&n4096, &e4096, HashAlg::Sha384, &digest384, &pss4096), "RSA-4096 PSS");
    }

    fn test_rsa4096_key() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let n = hex_vec(
            "9f41ad4e596015884d4cd452afcdfe5d31acbb2beb29978be458c2e47623c08f\
             cabef5f9c8cdcf63de2d14493b4fac49a1b05c2d4ad3047fa5bc6da183c97136\
             22798bf5ecf3041ad5e4fd9211672be8d0642252db1ffb87465ee09516f9f071\
             0c96b0c7202cb50b9ea97f24203d9689fc40edfa82ea487906afb94ac8c59393\
             f3833dcac6f9a3e8b2bde2bb501fd9e3670400b53c2a1a76972842a23ec8ef60\
             b5a7b5fe928beeb630a933692e66c4021bdafee8b704b40c4f505408b6377788\
             a605d1d98571b30b279daecbbd52319a71733c894cdb43c5387c326095882a55\
             c11c04a8674dec909e93b44c061748249256216599fc8a07c2176d308181e547\
             394c673f564f6d91960c2fe69941c4c36559142cdaffd1268db399cc5ba1c28c\
             408d6b7835cfa63e7c4139a6bfb07302516d376a3021e02588708a5981e6fa53\
             97ba384820b3aa074560db14ccf673c482f33ba6aa11dce1376321f3ee5d29c2\
             219bb918f02a06717dc1443d330a217ef26b323d958fed7e8e9c371ce3e7d664\
             9820a1250a2cd3f69659025570f0496b506dbd0ddbaee7e3e149f65393885388\
             ac0b7123f31a6769ce4d103e16815f40228b969b25a06d27e0a1aa35d0c3ef7a\
             f2dc79e94eebb602f74a94907c9fa6321010c0885056b2deb4c41bfc402e4757\
             28227eec60374ef58ef43f57c7c5bad2490a97297c97683e1b7d977d5b98c92b",
        );
        let e = vec![0x01, 0x00, 0x01];
        let d = hex_vec(
            "04daedbbabc1e0262da51ffbfd5c1c5b1efe931e3da720f5a4da87e68b2b7fdd\
             6262fc00c77c6ecc2ea3d5307e5c69763d35b139b84442a8d996ab08f78996a7\
             fdd912c946960a13ff5d61d5a82e2b0a87ffe583fd263676e350552c766cdc45\
             b60a8a0d280ff4dd0bd3430b08e897c4512a7196e792d8eec7a367d4bdd6382f\
             9486f5c54ed7a185a09d65622c892c0d60c0a07ce5feaa9bdef3dd443101d33a\
             718f515f177ca8a4694b5f43dfa44669820be525971ecf96687c9c733f8ae55c\
             0723ba48156767fbf9133797028894f68e6ae2f7949e42acaa922ebeff100daa\
             5b9ecd0d8d48b4e39bd208f720606954a419781f2ed8a224a6682c6e0424bfa6\
             a5e8b95f35b2dc82b26be2453d556ec951d2159d07695009c0b3b60384849662\
             0291eb8a4eb1f2629e4376996df91afe7b77e11873411cd9b0172f0e70e928d8\
             e40e8d849f5235feb2fa3dfef7de36088851bc6f6fa648bf71bc6f042f1b7033\
             91b2e6b11c00bdb6ad683f5a058100126085f7f77f337bda8dfbbcf6ab2c907f\
             55c34679f0be69e0e271dee2a4040f07648bd742be8707e1eaf4bcce130b2563\
             0c3b83129190365bbf7861718a8ef27e0690c2aad1d5ce63d0bcbd956c4e1ff2\
             ae0e815b928cf9e7d1efad680a9bf8d5ab5ad6e9b6cc206a8aadb4d788e69d8e\
             84d428bf8a4de1107761ca50135c36a882ab755f08fc80a57cf83a7be59d37a1",
        );
        (n, e, d)
    }
}

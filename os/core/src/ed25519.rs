#![forbid(unsafe_code)]
//! Ed25519 (RFC 8032 §5.1) signing and strict verification, in pure Rust.
//!
//! The field is GF(2^255 - 19) in five 51-bit limbs with `u128` products; points are extended
//! twisted Edwards coordinates (a = -1) added with the complete unified formula, so doubling and
//! the identity need no special cases. Scalars mod L are reduced bit-serially.
//!
//! Secret-dependent work (the clamped scalar, the nonce, `r + k·a`) runs without
//! secret-dependent branches or table indices: field arithmetic is branch-free, the scalar ladder
//! always adds and selects with a mask, and the mod-L reduction subtracts with a mask.
//!
//! Verification is strict and cofactorless, the usual "verify_strict" rules:
//! - `S` must be canonical (`S < L`), which removes signature malleability;
//! - `A` and `R` must be canonical encodings (`y < p`, a valid `x`, no `-0`);
//! - `A` and `R` must not be of small order (`[8]P` is the identity), so the all-identity forgery
//!   and the other small-subgroup tricks fail;
//! - `[S]B == R + [k]A` with `k = SHA-512(R || A || M) mod L`, checked by comparing the encoding
//!   of `[S]B - [k]A` with the signature's `R` bytes in constant time.

use crate::sha512::Sha512;

pub const PUBLIC_KEY_LEN: usize = 32;
pub const SECRET_KEY_LEN: usize = 32;
pub const SIGNATURE_LEN: usize = 64;

/// Why a signature was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `S >= L`: a malleated or malformed signature.
    NonCanonicalScalar,
    /// The public key is not a canonical encoding of a curve point.
    InvalidPublicKey,
    /// `R` is not a canonical encoding of a curve point.
    InvalidR,
    /// The public key or `R` lies in the small (torsion) subgroup.
    SmallOrder,
    /// The equation does not hold: wrong key, message or signature.
    Mismatch,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Error::NonCanonicalScalar => "signature scalar S is not below the group order (non-canonical)",
            Error::InvalidPublicKey => "public key is not a canonical curve point",
            Error::InvalidR => "signature R is not a canonical curve point",
            Error::SmallOrder => "public key or signature R has small order",
            Error::Mismatch => "signature does not match the key and message",
        })
    }
}

// ---- GF(2^255 - 19) --------------------------------------------------------------------------

const MASK51: u64 = (1 << 51) - 1;

#[derive(Clone, Copy)]
struct Fe([u64; 5]);

impl Fe {
    const ZERO: Fe = Fe([0; 5]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    #[cfg(test)]
    fn small(n: u64) -> Fe {
        Fe([n, 0, 0, 0, 0])
    }

    /// The low 255 bits of `b` (bit 255 is the caller's).
    fn from_bytes(b: &[u8; 32]) -> Fe {
        let load = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        Fe([
            load(0) & MASK51,
            (load(6) >> 3) & MASK51,
            (load(12) >> 6) & MASK51,
            (load(19) >> 1) & MASK51,
            (load(24) >> 12) & MASK51,
        ])
    }

    /// Carries every limb below 2^52 (inputs below 2^63).
    fn carry(mut l: [u64; 5]) -> Fe {
        let c: [u64; 5] = core::array::from_fn(|i| l[i] >> 51);
        for x in &mut l {
            *x &= MASK51;
        }
        l[0] += c[4] * 19;
        l[1] += c[0];
        l[2] += c[1];
        l[3] += c[2];
        l[4] += c[3];
        Fe(l)
    }

    /// The canonical little-endian encoding (fully reduced mod p).
    fn to_bytes(self) -> [u8; 32] {
        let mut l = Fe::carry(self.0).0;
        let mut q = (l[0] + 19) >> 51;
        q = (l[1] + q) >> 51;
        q = (l[2] + q) >> 51;
        q = (l[3] + q) >> 51;
        q = (l[4] + q) >> 51;
        l[0] += 19 * q;
        l[1] += l[0] >> 51;
        l[0] &= MASK51;
        l[2] += l[1] >> 51;
        l[1] &= MASK51;
        l[3] += l[2] >> 51;
        l[2] &= MASK51;
        l[4] += l[3] >> 51;
        l[3] &= MASK51;
        l[4] &= MASK51;
        let words = [l[0] | l[1] << 51, l[1] >> 13 | l[2] << 38, l[2] >> 26 | l[3] << 25, l[3] >> 39 | l[4] << 12];
        let mut out = [0u8; 32];
        for (chunk, w) in out.chunks_exact_mut(8).zip(words) {
            chunk.copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn add(self, o: Fe) -> Fe {
        Fe::carry(core::array::from_fn(|i| self.0[i] + o.0[i]))
    }

    /// `self - o`, adding 16p first so no limb underflows (limbs below 2^55).
    fn sub(self, o: Fe) -> Fe {
        const P16: [u64; 5] = [
            16 * ((1 << 51) - 19),
            16 * ((1 << 51) - 1),
            16 * ((1 << 51) - 1),
            16 * ((1 << 51) - 1),
            16 * ((1 << 51) - 1),
        ];
        Fe::carry(core::array::from_fn(|i| (self.0[i] + P16[i]) - o.0[i]))
    }

    fn neg(self) -> Fe {
        Fe::ZERO.sub(self)
    }

    fn mul(self, o: Fe) -> Fe {
        let a = self.0;
        let b = o.0;
        let m = |x: u64, y: u64| (x as u128) * (y as u128);
        let b19: [u64; 5] = core::array::from_fn(|i| b[i] * 19);
        let c0 = m(a[0], b[0]) + m(a[4], b19[1]) + m(a[3], b19[2]) + m(a[2], b19[3]) + m(a[1], b19[4]);
        let mut c1 = m(a[1], b[0]) + m(a[0], b[1]) + m(a[4], b19[2]) + m(a[3], b19[3]) + m(a[2], b19[4]);
        let mut c2 = m(a[2], b[0]) + m(a[1], b[1]) + m(a[0], b[2]) + m(a[4], b19[3]) + m(a[3], b19[4]);
        let mut c3 = m(a[3], b[0]) + m(a[2], b[1]) + m(a[1], b[2]) + m(a[0], b[3]) + m(a[4], b19[4]);
        let mut c4 = m(a[4], b[0]) + m(a[3], b[1]) + m(a[2], b[2]) + m(a[1], b[3]) + m(a[0], b[4]);
        let mut out = [0u64; 5];
        c1 += c0 >> 51;
        out[0] = (c0 as u64) & MASK51;
        c2 += c1 >> 51;
        out[1] = (c1 as u64) & MASK51;
        c3 += c2 >> 51;
        out[2] = (c2 as u64) & MASK51;
        c4 += c3 >> 51;
        out[3] = (c3 as u64) & MASK51;
        let carry = (c4 >> 51) as u64;
        out[4] = (c4 as u64) & MASK51;
        out[0] += carry * 19;
        out[1] += out[0] >> 51;
        out[0] &= MASK51;
        Fe(out)
    }

    fn square(self) -> Fe {
        self.mul(self)
    }

    /// `self^e` for a public exponent `e` (little-endian bytes).
    fn pow(self, e: &[u8; 32]) -> Fe {
        let mut r = Fe::ONE;
        for i in (0..256).rev() {
            r = r.square();
            if (e[i / 8] >> (i % 8)) & 1 == 1 {
                r = r.mul(self);
            }
        }
        r
    }

    fn invert(self) -> Fe {
        // p - 2 = 2^255 - 21
        let mut e = [0xff; 32];
        e[0] = 0xeb;
        e[31] = 0x7f;
        self.pow(&e)
    }

    fn is_zero(self) -> bool {
        ct_eq(&self.to_bytes(), &[0; 32])
    }

    fn eq(self, o: Fe) -> bool {
        ct_eq(&self.to_bytes(), &o.to_bytes())
    }

    fn is_negative(self) -> bool {
        self.to_bytes()[0] & 1 == 1
    }

    /// `if flag { b } else { a }` without a branch.
    fn select(a: Fe, b: Fe, flag: u64) -> Fe {
        let mask = 0u64.wrapping_sub(flag & 1);
        Fe(core::array::from_fn(|i| a.0[i] ^ (mask & (a.0[i] ^ b.0[i]))))
    }
}

/// Constant-time equality of two byte strings of equal length.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    core::hint::black_box(diff) == 0
}

// RFC 8032 constants in radix 2^51, reduced mod p. The base point has
// y = 4/5, even x and t = xy. No lazy initialization in the boot path.
const D: Fe = Fe([929955233495203, 466365720129213, 1662059464998953, 2033849074728123, 1442794654840575]);
const D2: Fe = Fe([1859910466990425, 932731440258426, 1072319116312658, 1815898335770999, 633789495995903]);
const SQRT_M1: Fe = Fe([1718705420411056, 234908883556509, 2233514472574048, 2117202627021982, 765476049583133]);
const BASE: Point = Point {
    x: Fe([1738742601995546, 1146398526822698, 2070867633025821, 562264141797630, 587772402128613]),
    y: Fe([1801439850948184, 1351079888211148, 450359962737049, 900719925474099, 1801439850948198]),
    z: Fe::ONE,
    t: Fe([1841354044333475, 16398895984059, 755974180946558, 900171276175154, 1821297809914039]),
};

// ---- points --------------------------------------------------------------------------------

/// Extended coordinates: x = X/Z, y = Y/Z, x·y = T/Z.
#[derive(Clone, Copy)]
struct Point {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

impl Point {
    const IDENTITY: Point = Point { x: Fe::ZERO, y: Fe::ONE, z: Fe::ONE, t: Fe::ZERO };

    /// The complete addition law for a = -1 (add-2008-hwcd-3), valid for doubling too.
    fn add(&self, o: &Point) -> Point {
        let a = self.y.sub(self.x).mul(o.y.sub(o.x));
        let b = self.y.add(self.x).mul(o.y.add(o.x));
        let c = self.t.mul(D2).mul(o.t);
        let d = self.z.add(self.z).mul(o.z);
        let (e, f, g, h) = (b.sub(a), d.sub(c), d.add(c), b.add(a));
        Point { x: e.mul(f), y: g.mul(h), z: f.mul(g), t: e.mul(h) }
    }

    fn neg(&self) -> Point {
        Point { x: self.x.neg(), y: self.y, z: self.z, t: self.t.neg() }
    }

    fn select(a: &Point, b: &Point, flag: u64) -> Point {
        Point {
            x: Fe::select(a.x, b.x, flag),
            y: Fe::select(a.y, b.y, flag),
            z: Fe::select(a.z, b.z, flag),
            t: Fe::select(a.t, b.t, flag),
        }
    }

    /// `[s]P` for a 256-bit little-endian scalar: double, always add, select by the bit.
    fn mul(&self, s: &[u8; 32]) -> Point {
        let mut acc = Point::IDENTITY;
        for i in (0..256).rev() {
            acc = acc.add(&acc);
            let sum = acc.add(self);
            acc = Point::select(&acc, &sum, u64::from((s[i / 8] >> (i % 8)) & 1));
        }
        acc
    }

    fn is_identity(&self) -> bool {
        self.x.is_zero() && self.y.eq(self.z)
    }

    /// `[8]P` is the identity: P lies in the torsion subgroup (orders 1, 2, 4, 8).
    fn has_small_order(&self) -> bool {
        let p2 = self.add(self);
        let p4 = p2.add(&p2);
        p4.add(&p4).is_identity()
    }

    fn compress(&self) -> [u8; 32] {
        let zi = self.z.invert();
        let x = self.x.mul(zi);
        let mut out = self.y.mul(zi).to_bytes();
        out[31] |= (x.is_negative() as u8) << 7;
        out
    }
}

fn decompress_with(enc: &[u8; 32], d: Fe, sqrt_m1: Fe) -> Option<Point> {
    let sign = enc[31] >> 7;
    let mut y_bytes = *enc;
    y_bytes[31] &= 0x7f;
    let y = Fe::from_bytes(&y_bytes);
    // Canonical: y < p, i.e. the reduced encoding gives the same bytes back.
    if !ct_eq(&y.to_bytes(), &y_bytes) {
        return None;
    }
    let yy = y.square();
    let u = yy.sub(Fe::ONE);
    let v = d.mul(yy).add(Fe::ONE);
    // x = u v^3 (u v^7)^((p-5)/8)
    let v3 = v.square().mul(v);
    let v7 = v3.square().mul(v);
    let mut e = [0xff; 32];
    e[0] = 0xfd;
    e[31] = 0x0f; // (p - 5) / 8 = 2^252 - 3
    let mut x = u.mul(v3).mul(u.mul(v7).pow(&e));
    let vxx = v.mul(x.square());
    if !vxx.eq(u) {
        if !vxx.eq(u.neg()) {
            return None;
        }
        x = x.mul(sqrt_m1);
    }
    if x.is_zero() && sign == 1 {
        return None; // "-0" is not canonical
    }
    if x.is_negative() != (sign == 1) {
        x = x.neg();
    }
    Some(Point { x, y, z: Fe::ONE, t: x.mul(y) })
}

fn decompress(enc: &[u8; 32]) -> Option<Point> {
    decompress_with(enc, D, SQRT_M1)
}

// ---- scalars mod L ---------------------------------------------------------------------------

/// L = 2^252 + 27742317777372353535851937790883648493, little-endian 64-bit words.
const L: [u64; 4] = [0x5812631a5cf5d3ed, 0x14def9dea2f79cd6, 0, 0x1000000000000000];

/// `r - L` if that does not borrow, else `r`, without a branch (`r < 2L`).
fn sub_l_if_ge(r: &mut [u64; 5]) {
    let mut t = [0u64; 5];
    let mut borrow = 0u64;
    for i in 0..5 {
        let li = if i < 4 { L[i] } else { 0 };
        let (d1, b1) = r[i].overflowing_sub(li);
        let (d2, b2) = d1.overflowing_sub(borrow);
        t[i] = d2;
        borrow = u64::from(b1 | b2);
    }
    let keep = 0u64.wrapping_sub(borrow); // all ones when r < L
    for i in 0..5 {
        r[i] = (r[i] & keep) | (t[i] & !keep);
    }
}

/// A little-endian integer of up to 512 bits, reduced mod L.
fn reduce_mod_l(words: &[u64; 8]) -> [u8; 32] {
    let mut r = [0u64; 5];
    for i in (0..512).rev() {
        let bit = (words[i / 64] >> (i % 64)) & 1;
        for j in (1..5).rev() {
            r[j] = r[j] << 1 | r[j - 1] >> 63;
        }
        r[0] = r[0] << 1 | bit;
        sub_l_if_ge(&mut r);
    }
    let mut out = [0u8; 32];
    for (chunk, w) in out.chunks_exact_mut(8).zip(r) {
        chunk.copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn words<const N: usize>(bytes: &[u8]) -> [u64; N] {
    core::array::from_fn(|i| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap()))
}

fn hash_mod_l(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    reduce_mod_l(&words::<8>(&h.finish()))
}

/// `(r + k·a) mod L`.
fn mul_add_mod_l(k: &[u8; 32], a: &[u8; 32], r: &[u8; 32]) -> [u8; 32] {
    let (k, a, r) = (words::<4>(k), words::<4>(a), words::<4>(r));
    let mut acc = [0u128; 9];
    for i in 0..4 {
        for j in 0..4 {
            let p = (k[i] as u128) * (a[j] as u128);
            acc[i + j] += p & u128::from(u64::MAX);
            acc[i + j + 1] += p >> 64;
        }
        acc[i] += r[i] as u128;
    }
    let mut out = [0u64; 8];
    let mut carry = 0u128;
    for i in 0..8 {
        let v = acc[i] + carry;
        out[i] = v as u64;
        carry = v >> 64;
    }
    reduce_mod_l(&out)
}

fn is_canonical_scalar(s: &[u8; 32]) -> bool {
    let s = words::<4>(s);
    for i in (0..4).rev() {
        if s[i] != L[i] {
            return s[i] < L[i];
        }
    }
    false
}

// ---- keys ----------------------------------------------------------------------------------

/// An Ed25519 signing key: the 32-byte seed and what RFC 8032 derives from it.
pub struct SigningKey {
    seed: [u8; 32],
    scalar: [u8; 32],
    prefix: [u8; 32],
    public: [u8; 32],
}

impl SigningKey {
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let h = Sha512::digest(seed);
        let mut scalar: [u8; 32] = h[..32].try_into().unwrap();
        scalar[0] &= 248;
        scalar[31] &= 127;
        scalar[31] |= 64;
        let prefix = h[32..].try_into().unwrap();
        let public = BASE.mul(&scalar).compress();
        Self { seed: *seed, scalar, prefix, public }
    }

    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.public
    }

    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        let r = hash_mod_l(&[&self.prefix[..], msg]);
        let big_r = BASE.mul(&r).compress();
        let k = hash_mod_l(&[&big_r[..], &self.public[..], msg]);
        let s = mul_add_mod_l(&k, &self.scalar, &r);
        let mut sig = [0u8; 64];
        sig[..32].copy_from_slice(&big_r);
        sig[32..].copy_from_slice(&s);
        sig
    }
}

impl Drop for SigningKey {
    fn drop(&mut self) {
        for b in self.seed.iter_mut().chain(&mut self.scalar).chain(&mut self.prefix) {
            *b = 0;
        }
        core::hint::black_box(&self.seed);
    }
}

/// Strict verification (see the module comment).
pub fn verify(public: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> Result<(), Error> {
    let r_bytes: [u8; 32] = sig[..32].try_into().unwrap();
    let s: [u8; 32] = sig[32..].try_into().unwrap();
    if !is_canonical_scalar(&s) {
        return Err(Error::NonCanonicalScalar);
    }
    let a = decompress(public).ok_or(Error::InvalidPublicKey)?;
    let r = decompress(&r_bytes).ok_or(Error::InvalidR)?;
    if a.has_small_order() || r.has_small_order() {
        return Err(Error::SmallOrder);
    }
    let k = hash_mod_l(&[&r_bytes[..], &public[..], msg]);
    let check = BASE.mul(&s).add(&a.neg().mul(&k));
    if ct_eq(&check.compress(), &r_bytes) {
        Ok(())
    } else {
        Err(Error::Mismatch)
    }
}

/// Sign the exact kernel and TOML bytes, including any trailing newlines.
pub fn boot_message(kernel: &[u8], config: &[u8]) -> [u8; 72] {
    use crate::ota::Sha256;
    let mut msg = [0; 72];
    msg[..8].copy_from_slice(b"MKPKRN01");
    msg[8..40].copy_from_slice(&Sha256::digest(kernel));
    msg[40..].copy_from_slice(&Sha256::digest(config));
    msg
}

pub fn verify_boot_signature(owner_pk: &[u8; 32], kernel: &[u8], config: &[u8], sig: &[u8; 64]) -> bool {
    verify(owner_pk, &boot_message(kernel, config), sig).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha512::hex;

    fn parse_hex(s: &str) -> Result<alloc::vec::Vec<u8>, core::num::ParseIntError> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i+2], 16)).collect()
    }

    #[test]
    fn boot_signature_binds_both_files_and_domain() {
        let key = SigningKey::from_seed(&[9; 32]);
        let pk = key.public_key();
        let message = boot_message(b"kernel", b"config");
        assert_eq!(&message[..8], b"MKPKRN01");
        let sig = key.sign(&message);
        assert!(verify_boot_signature(&pk, b"kernel", b"config", &sig));
        assert!(!verify_boot_signature(&pk, b"other", b"config", &sig));
        assert!(!verify_boot_signature(&pk, b"kernel", b"other", &sig));
        assert!(!verify_boot_signature(&pk, b"kernel", b"config", &key.sign(&message[8..])));
    }

    fn arr<const N: usize>(s: &str) -> [u8; N] {
        parse_hex(s).unwrap().try_into().unwrap()
    }

    /// RFC 8032 §7.1, TEST 1..3: secret, public, message, signature.
    const VECTORS: [(&str, &str, &str, &str); 3] = [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
    ];

    #[test]
    fn curve_constants_and_group_order() {
        assert!(D.eq(Fe::small(121665).neg().mul(Fe::small(121666).invert())));
        assert!(D2.eq(D.add(D)));
        assert!(BASE.t.eq(BASE.x.mul(BASE.y)));
        let decoded = decompress(&BASE.compress()).unwrap();
        assert!(decoded.x.eq(BASE.x) && !BASE.x.is_negative());
        assert_eq!(hex(&D.to_bytes()), "a3785913ca4deb75abd841414d0a700098e879777940c78c73fe6f2bee6c0352");
        assert!(SQRT_M1.square().eq(Fe::ONE.neg()), "sqrt(-1)^2 == -1");
        assert!(BASE.y.eq(Fe::small(4).mul(Fe::small(5).invert())), "B.y == 4/5");
        let mut l_bytes = [0u8; 32];
        for (chunk, w) in l_bytes.chunks_exact_mut(8).zip(L) {
            chunk.copy_from_slice(&w.to_le_bytes());
        }
        assert!(BASE.mul(&l_bytes).is_identity(), "[L]B is the identity");
        assert!(!BASE.has_small_order(), "B is of prime order");
        // p itself and 2^255 - 1 reduce to the canonical encodings of 0 and 18.
        let p_bytes = arr::<32>("edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f");
        assert_eq!(Fe::from_bytes(&p_bytes).to_bytes(), [0; 32]);
        assert_eq!(Fe::from_bytes(&[0xff; 32]).to_bytes()[0], 18);
    }

    #[test]
    fn rfc8032_vectors_sign_and_verify() {
        for (i, (secret, public, msg, sig)) in VECTORS.iter().enumerate() {
            let key = SigningKey::from_seed(&arr(secret));
            assert_eq!(hex(&key.public_key()), *public, "vector {} public key", i + 1);
            let msg = parse_hex(msg).unwrap();
            let signed = key.sign(&msg);
            assert_eq!(hex(&signed), *sig, "vector {} signature", i + 1);
            assert_eq!(verify(&arr(public), &msg, &signed), Ok(()), "vector {} verifies", i + 1);
        }
    }

    #[test]
    fn tampering_and_malleability_are_rejected() {
        let (secret, public, _, _) = VECTORS[2];
        let key = SigningKey::from_seed(&arr(secret));
        let public: [u8; 32] = arr(public);
        let msg = b"MakepadOS release 1.0".to_vec();
        let sig = key.sign(&msg);
        assert_eq!(verify(&public, &msg, &sig), Ok(()));
        for bit in [0, 7, 8 * 10 + 3, msg.len() * 8 - 1] {
            let mut m = msg.clone();
            m[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(verify(&public, &m, &sig), Err(Error::Mismatch), "message bit {bit}");
        }
        for bit in [0, 100, 255, 256, 300, 500] {
            let mut s = sig;
            s[bit / 8] ^= 1 << (bit % 8);
            assert!(verify(&public, &msg, &s).is_err(), "signature bit {bit}");
        }
        for bit in [0, 1, 128, 254, 255] {
            let mut p = public;
            p[bit / 8] ^= 1 << (bit % 8);
            assert!(verify(&p, &msg, &sig).is_err(), "public key bit {bit}");
        }
        // S + L passes a lax verifier ([S + L]B == [S]B): the strict one refuses it.
        let mut s_plus_l = [0u64; 4];
        let s = words::<4>(&sig[32..]);
        let mut carry = 0u128;
        for i in 0..4 {
            let v = s[i] as u128 + L[i] as u128 + carry;
            s_plus_l[i] = v as u64;
            carry = v >> 64;
        }
        assert_eq!(carry, 0);
        let mut malleated = sig;
        for (i, w) in s_plus_l.iter().enumerate() {
            malleated[32 + i * 8..40 + i * 8].copy_from_slice(&w.to_le_bytes());
        }
        assert_eq!(verify(&public, &msg, &malleated), Err(Error::NonCanonicalScalar));
        let mut s_is_l = sig;
        for (i, w) in L.iter().enumerate() {
            s_is_l[32 + i * 8..40 + i * 8].copy_from_slice(&w.to_le_bytes());
        }
        assert_eq!(verify(&public, &msg, &s_is_l), Err(Error::NonCanonicalScalar));
    }

    #[test]
    fn non_canonical_invalid_and_small_order_points_are_rejected() {
        let key = SigningKey::from_seed(&[7; 32]);
        let msg = b"strict";
        let sig = key.sign(msg);
        let public = key.public_key();
        // y = p and y = p + 1 (the latter would alias the identity) are not canonical.
        for enc in [
            "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
            "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        ] {
            assert!(decompress(&arr(enc)).is_none(), "{enc} is non-canonical");
            assert_eq!(verify(&arr(enc), msg, &sig), Err(Error::InvalidPublicKey), "{enc} as key");
            let mut s = sig;
            s[..32].copy_from_slice(&arr::<32>(enc));
            assert_eq!(verify(&public, msg, &s), Err(Error::InvalidR), "{enc} as R");
        }
        // "-0": the identity's y with the sign bit set.
        let mut neg_zero = [0u8; 32];
        neg_zero[0] = 1;
        neg_zero[31] = 0x80;
        assert!(decompress(&neg_zero).is_none());
        // Some small y has no x on the curve.
        let off_curve = (2u8..64)
            .map(|y| {
                let mut e = [0u8; 32];
                e[0] = y;
                e
            })
            .find(|e| decompress(e).is_none())
            .expect("an off-curve y below 64");
        assert_eq!(verify(&off_curve, msg, &sig), Err(Error::InvalidPublicKey));
        // The torsion points: identity (order 1), (0, -1) (order 2), (±sqrt(-1), 0) (order 4).
        let identity = arr::<32>("0100000000000000000000000000000000000000000000000000000000000000");
        let order2 = arr::<32>("ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f");
        let order4 = [0u8; 32];
        let mut order4_neg = [0u8; 32];
        order4_neg[31] = 0x80;
        for small in [identity, order2, order4, order4_neg] {
            let p = decompress(&small).expect("torsion points decode");
            assert!(p.has_small_order());
            assert_eq!(verify(&small, msg, &sig), Err(Error::SmallOrder));
        }
        // The all-identity forgery: A = R = identity, S = 0 satisfies the bare equation.
        let mut forged = [0u8; 64];
        forged[..32].copy_from_slice(&identity);
        assert_eq!(verify(&identity, b"anything", &forged), Err(Error::SmallOrder));
        // A small-order R under a real key is refused too.
        let mut small_r = sig;
        small_r[..32].copy_from_slice(&order2);
        assert_eq!(verify(&public, msg, &small_r), Err(Error::SmallOrder));
    }

    #[test]
    fn scalar_reduction_matches_wide_arithmetic() {
        // 2^512 - 1 mod L, and k·a + r mod L against reduce_mod_l of the plain sum.
        let all = reduce_mod_l(&[u64::MAX; 8]);
        assert!(is_canonical_scalar(&all));
        let k = hash_mod_l(&[&b"k"[..]]);
        let a = hash_mod_l(&[&b"a"[..]]);
        let zero = [0u8; 32];
        let ka = mul_add_mod_l(&k, &a, &zero);
        let one = {
            let mut o = [0u8; 32];
            o[0] = 1;
            o
        };
        assert_eq!(mul_add_mod_l(&k, &one, &zero), k, "k·1 = k");
        assert_eq!(mul_add_mod_l(&zero, &a, &k), k, "0·a + k = k");
        // [k·a]B == [k]([a]B)
        let b = BASE;
        assert_eq!(b.mul(&ka).compress(), b.mul(&a).mul(&k).compress());
    }
}

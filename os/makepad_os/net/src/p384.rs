//! NIST P-384 (secp384r1) pure integer Rust implementation (`#![forbid(unsafe_code)]`):
//! - `[u64; 6]` Montgomery arithmetic modulo `p` and `n`.
//! - Complete projective point addition for `a = -3` (Renes, Costello, Batina 2015, Algorithm 4).
//! - ECDSA-SHA384 verification (raw `r || s` and strict DER) plus RFC 6979 signing for tests.

use crate::hash_ext::{hmac_sha384, sha384};

type Uint = [u64; 6];

const ZERO: Uint = [0; 6];
const ONE: Uint = [1, 0, 0, 0, 0, 0];

struct Modulus {
    m: Uint,
    /// R^2 mod m where R = 2^384.
    rr: Uint,
    /// -1 / m[0] mod 2^64.
    factor: u64,
}

const P: Modulus = Modulus {
    m: [
        0x00000000ffffffff,
        0xffffffff00000000,
        0xfffffffffffffffe,
        0xffffffffffffffff,
        0xffffffffffffffff,
        0xffffffffffffffff,
    ],
    rr: [
        0xfffffffe00000001,
        0x0000000200000000,
        0xfffffffe00000000,
        0x0000000200000000,
        0x0000000000000001,
        0x0000000000000000,
    ],
    factor: 0x0000000100000001,
};

const N: Modulus = Modulus {
    m: [
        0xecec196accc52973,
        0x581a0db248b0a77a,
        0xc7634d81f4372ddf,
        0xffffffffffffffff,
        0xffffffffffffffff,
        0xffffffffffffffff,
    ],
    rr: [
        0x2d319b2419b409a9,
        0xff3d81e5df1aa419,
        0xbc3e483afcb82947,
        0xd40d49174aab1cc5,
        0x3fb05b7a28266895,
        0x0c84ee012b39bf21,
    ],
    factor: 0x6ed46089e88fdc45,
};

const B: Uint = [
    0x2a85c8edd3ec2aef,
    0xc656398d8a2ed19d,
    0x0314088f5013875a,
    0x181d9c6efe814112,
    0x988e056be3f82d19,
    0xb3312fa7e23ee7e4,
];

const GX: Uint = [
    0x3a545e3872760ab7,
    0x5502f25dbf55296c,
    0x59f741e082542a38,
    0x6e1d3b628ba79b98,
    0x8eb1c71ef320ad74,
    0xaa87ca22be8b0537,
];

const GY: Uint = [
    0x7a431d7c90ea0e5f,
    0x0a60b1ce1d7e819d,
    0xe9da3113b5f0b8c0,
    0xf8f41dbd289a147c,
    0x5d9e98bf9292dc29,
    0x3617de4a96262c6f,
];

fn uint_from_be(bytes: &[u8; 48]) -> Uint {
    core::array::from_fn(|i| {
        let o = (5 - i) * 8;
        u64::from_be_bytes(bytes[o..o + 8].try_into().unwrap())
    })
}

fn uint_to_be(v: &Uint) -> [u8; 48] {
    let mut out = [0u8; 48];
    for i in 0..6 {
        let o = (5 - i) * 8;
        out[o..o + 8].copy_from_slice(&v[i].to_be_bytes());
    }
    out
}

fn subtract(a: Uint, b: Uint) -> (Uint, u64) {
    let mut borrow = 0u64;
    let diff = core::array::from_fn(|i| {
        let (d, b1) = a[i].overflowing_sub(b[i]);
        let (d, b2) = d.overflowing_sub(borrow);
        borrow = u64::from(b1 | b2);
        d
    });
    (diff, borrow)
}

fn add(a: Uint, b: Uint) -> (Uint, u64) {
    let mut carry = 0u128;
    let sum = core::array::from_fn(|i| {
        let w = u128::from(a[i]) + u128::from(b[i]) + carry;
        carry = w >> 64;
        w as u64
    });
    (sum, carry as u64)
}

fn select(mask: u64, a: Uint, b: Uint) -> Uint {
    core::array::from_fn(|i| (a[i] & mask) | (b[i] & !mask))
}

fn is_zero(v: &Uint) -> bool {
    v.iter().fold(0u64, |acc, &w| acc | w) == 0
}

fn below(v: Uint, m: Uint) -> bool {
    subtract(v, m).1 == 1
}

impl Modulus {
    fn reduce(&self, value: Uint, carry: u64) -> Uint {
        let (diff, borrow) = subtract(value, self.m);
        let take_diff = carry | (borrow ^ 1);
        select(0u64.wrapping_sub(take_diff), diff, value)
    }

    fn add(&self, a: Uint, b: Uint) -> Uint {
        let (sum, carry) = add(a, b);
        self.reduce(sum, carry)
    }

    fn sub(&self, a: Uint, b: Uint) -> Uint {
        let (diff, borrow) = subtract(a, b);
        let m = self.m.map(|w| w & 0u64.wrapping_sub(borrow));
        add(diff, m).0
    }

    fn mul(&self, a: Uint, b: Uint) -> Uint {
        let mut t = [0u64; 13];
        for (i, ai) in a.into_iter().enumerate() {
            let mut carry = 0u128;
            for (j, bj) in b.into_iter().enumerate() {
                let v = u128::from(ai) * u128::from(bj) + u128::from(t[i + j]) + carry;
                t[i + j] = v as u64;
                carry = v >> 64;
            }
            t[i + 6] = carry as u64;
        }
        for i in 0..6 {
            let q = t[i].wrapping_mul(self.factor);
            let mut carry = 0u128;
            for (j, mj) in self.m.into_iter().enumerate() {
                let v = u128::from(q) * u128::from(mj) + u128::from(t[i + j]) + carry;
                t[i + j] = v as u64;
                carry = v >> 64;
            }
            for limb in &mut t[i + 6..] {
                let v = u128::from(*limb) + carry;
                *limb = v as u64;
                carry = v >> 64;
            }
        }
        self.reduce(t[6..12].try_into().unwrap(), t[12])
    }

    fn mont(&self, a: Uint) -> Uint {
        self.mul(a, self.rr)
    }

    fn square(&self, a: Uint) -> Uint {
        self.mul(a, a)
    }

    /// Fermat inversion of a Montgomery residue (`a^(m - 2) mod m`).
    fn inverse(&self, a: Uint) -> Uint {
        let exponent = subtract(self.m, [2, 0, 0, 0, 0, 0]).0;
        let mut result = self.mont(ONE);
        for i in (0..384).rev() {
            result = self.square(result);
            if (exponent[i / 64] >> (i % 64)) & 1 == 1 {
                result = self.mul(result, a);
            }
        }
        result
    }
}

#[derive(Clone, Copy)]
struct Point {
    x: Uint,
    y: Uint,
    z: Uint,
}

impl Point {
    fn identity() -> Point {
        Point { x: ZERO, y: P.mont(ONE), z: ZERO }
    }

    fn from_affine(x: Uint, y: Uint) -> Point {
        Point { x: P.mont(x), y: P.mont(y), z: P.mont(ONE) }
    }

    fn generator() -> Point {
        Point::from_affine(GX, GY)
    }

    /// Complete projective addition for `a = -3` (Renes, Costello, Batina 2015, Algorithm 4).
    fn add(&self, o: &Point) -> Point {
        let b = P.mont(B);
        let (x1, y1, z1, x2, y2, z2) = (self.x, self.y, self.z, o.x, o.y, o.z);
        let mut t0 = P.mul(x1, x2);
        let mut t1 = P.mul(y1, y2);
        let mut t2 = P.mul(z1, z2);
        let mut t3 = P.add(x1, y1);
        let mut t4 = P.add(x2, y2);
        t3 = P.mul(t3, t4);
        t4 = P.add(t0, t1);
        t3 = P.sub(t3, t4);
        t4 = P.add(y1, z1);
        let mut x3 = P.add(y2, z2);
        t4 = P.mul(t4, x3);
        x3 = P.add(t1, t2);
        t4 = P.sub(t4, x3);
        x3 = P.add(x1, z1);
        let mut y3 = P.add(x2, z2);
        x3 = P.mul(x3, y3);
        y3 = P.add(t0, t2);
        y3 = P.sub(x3, y3);
        let mut z3 = P.mul(b, t2);
        x3 = P.sub(y3, z3);
        z3 = P.add(x3, x3);
        x3 = P.add(x3, z3);
        z3 = P.sub(t1, x3);
        x3 = P.add(t1, x3);
        y3 = P.mul(b, y3);
        t1 = P.add(t2, t2);
        t2 = P.add(t1, t2);
        y3 = P.sub(y3, t2);
        y3 = P.sub(y3, t0);
        t1 = P.add(y3, y3);
        y3 = P.add(t1, y3);
        t1 = P.add(t0, t0);
        t0 = P.add(t1, t0);
        t0 = P.sub(t0, t2);
        t1 = P.mul(t4, y3);
        t2 = P.mul(t0, y3);
        y3 = P.mul(x3, z3);
        y3 = P.add(y3, t2);
        x3 = P.mul(x3, t3);
        x3 = P.sub(x3, t1);
        z3 = P.mul(t4, z3);
        t1 = P.mul(t3, t0);
        z3 = P.add(z3, t1);
        Point { x: x3, y: y3, z: z3 }
    }

    fn cswap(swap: u64, a: &mut Point, b: &mut Point) {
        let mask = 0u64.wrapping_sub(swap);
        let na = Point {
            x: select(mask, b.x, a.x),
            y: select(mask, b.y, a.y),
            z: select(mask, b.z, a.z),
        };
        let nb = Point {
            x: select(mask, a.x, b.x),
            y: select(mask, a.y, b.y),
            z: select(mask, a.z, b.z),
        };
        *a = na;
        *b = nb;
    }

    fn mul(&self, k: &Uint) -> Point {
        let mut r0 = Point::identity();
        let mut r1 = *self;
        for i in (0..384).rev() {
            let bit = (k[i / 64] >> (i % 64)) & 1;
            Point::cswap(bit, &mut r0, &mut r1);
            r1 = r0.add(&r1);
            r0 = r0.add(&r0);
            Point::cswap(bit, &mut r0, &mut r1);
        }
        r0
    }

    /// Fast public double-scalar multiplication `u1 * G + u2 * Q` (Shamir's trick) for verification.
    fn mul_add_public(u1: &Uint, q: &Point, u2: &Uint) -> Point {
        let g = Point::generator();
        let gq = g.add(q);
        let mut acc = Point::identity();
        let mut started = false;
        for i in (0..384).rev() {
            if started {
                acc = acc.add(&acc);
            }
            let b1 = (u1[i / 64] >> (i % 64)) & 1;
            let b2 = (u2[i / 64] >> (i % 64)) & 1;
            match (b1, b2) {
                (0, 0) => {}
                (1, 0) => {
                    acc = if started { acc.add(&g) } else { g };
                    started = true;
                }
                (0, 1) => {
                    acc = if started { acc.add(q) } else { *q };
                    started = true;
                }
                (1, 1) => {
                    acc = if started { acc.add(&gq) } else { gq };
                    started = true;
                }
                _ => unreachable!(),
            }
        }
        acc
    }

    fn to_affine(&self) -> Option<(Uint, Uint)> {
        if is_zero(&self.z) {
            return None;
        }
        let zi = P.inverse(self.z);
        Some((P.mul(P.mul(self.x, zi), ONE), P.mul(P.mul(self.y, zi), ONE)))
    }

    fn decode(bytes: &[u8; 97]) -> Option<Point> {
        if bytes[0] != 4 {
            return None;
        }
        let x = uint_from_be(bytes[1..49].try_into().unwrap());
        let y = uint_from_be(bytes[49..97].try_into().unwrap());
        if !below(x, P.m) || !below(y, P.m) {
            return None;
        }
        let p = Point::from_affine(x, y);
        let x3 = P.mul(P.square(p.x), p.x);
        let three_x = P.add(p.x, P.add(p.x, p.x));
        let rhs = P.add(P.sub(x3, three_x), P.mont(B));
        (P.square(p.y) == rhs).then_some(p)
    }

    fn encode(x: &Uint, y: &Uint) -> [u8; 97] {
        let mut out = [0u8; 97];
        out[0] = 4;
        out[1..49].copy_from_slice(&uint_to_be(x));
        out[49..97].copy_from_slice(&uint_to_be(y));
        out
    }
}

fn scalar(d: &[u8; 48]) -> Option<Uint> {
    let v = uint_from_be(d);
    (!is_zero(&v) && below(v, N.m)).then_some(v)
}

/// Validates that `pub_x963` is a valid uncompressed secp384r1 point on the curve.
pub fn p384_validate_public(pub_x963_97: &[u8; 97]) -> bool {
    Point::decode(pub_x963_97).is_some()
}

/// Computes the uncompressed X9.63 public point (`0x04 || X || Y`, 97 bytes) for secret `d`.
pub fn p384_public_from_secret(d: &[u8; 48]) -> Option<[u8; 97]> {
    let (x, y) = Point::generator().mul(&scalar(d)?).to_affine()?;
    Some(Point::encode(&x, &y))
}

/// secp384r1 ECDH (SEC 1 3.3.1): the 48-byte big-endian X coordinate of `d * peer`, or None for
/// a peer point off the curve, a secret outside [1, n - 1] or a result at infinity.
pub fn p384_ecdh(d: &[u8; 48], peer_x963_97: &[u8; 97]) -> Option<[u8; 48]> {
    let q = Point::decode(peer_x963_97)?;
    let (x, _) = q.mul(&scalar(d)?).to_affine()?;
    Some(uint_to_be(&x))
}

/// Deterministic ECDSA-P384-SHA384 (RFC 6979): returns `r || s` (96 bytes).
pub fn p384_sign_rfc6979(d: &[u8; 48], msg: &[u8]) -> Option<[u8; 96]> {
    let dk = scalar(d)?;
    let hash = sha384(msg);
    let e = N.reduce(uint_from_be(&hash), 0);
    let h1 = uint_to_be(&e);
    let mut v = [1u8; 48];
    let mut k = [0u8; 48];
    k = hmac_sha384(&k, &[&v, &[0], d, &h1]);
    v = hmac_sha384(&k, &[&v]);
    k = hmac_sha384(&k, &[&v, &[1], d, &h1]);
    v = hmac_sha384(&k, &[&v]);
    loop {
        v = hmac_sha384(&k, &[&v]);
        if let Some(nonce) = scalar(&v) {
            if let Some((x, _)) = Point::generator().mul(&nonce).to_affine() {
                let r = N.reduce(x, 0);
                let k_inv = N.inverse(N.mont(nonce));
                let rd = N.mul(N.mont(r), dk);
                let s = N.mul(k_inv, N.add(e, rd));
                if !is_zero(&r) && !is_zero(&s) {
                    let mut sig = [0u8; 96];
                    sig[..48].copy_from_slice(&uint_to_be(&r));
                    sig[48..96].copy_from_slice(&uint_to_be(&s));
                    return Some(sig);
                }
            }
        }
        k = hmac_sha384(&k, &[&v, &[0]]);
        v = hmac_sha384(&k, &[&v]);
    }
}

/// Verifies a raw `r || s` (96 bytes) secp384r1 ECDSA signature over `digest48` (SHA-384 digest).
pub fn p384_ecdsa_verify(pub_x963_97: &[u8; 97], digest48: &[u8; 48], sig_rs: &[u8; 96]) -> bool {
    let Some(q) = Point::decode(pub_x963_97) else { return false };
    let r = uint_from_be(sig_rs[..48].try_into().unwrap());
    let s = uint_from_be(sig_rs[48..96].try_into().unwrap());
    if is_zero(&r) || is_zero(&s) || !below(r, N.m) || !below(s, N.m) {
        return false;
    }
    let e = N.reduce(uint_from_be(digest48), 0);
    let w = N.inverse(N.mont(s));
    let u1 = N.mul(e, w);
    let u2 = N.mul(r, w);
    let sum = Point::mul_add_public(&u1, &q, &u2);
    match sum.to_affine() {
        Some((x, _)) => N.reduce(x, 0) == r,
        None => false,
    }
}

/// Strict DER TLV reader (minimal length encoding, no indefinite lengths).
fn der_read_strict(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = buf.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    let len = if first < 0x80 {
        first as usize
    } else {
        let n = (first & 0x7F) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        if rest[0] == 0 {
            return None; // non-minimal length encoding
        }
        let len = rest[..n].iter().fold(0usize, |acc, &b| (acc << 8) | b as usize);
        if len < 0x80 {
            return None; // should have used short form
        }
        rest = &rest[n..];
        len
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// Decodes a strict DER `ECDSA-Sig-Value` into 96-byte `r || s`.
pub fn p384_ecdsa_raw_from_der(der: &[u8]) -> Option<[u8; 96]> {
    let (0x30, body, rest) = der_read_strict(der)? else { return None };
    if !rest.is_empty() {
        return None;
    }
    let (0x02, r, body) = der_read_strict(body)? else { return None };
    let (0x02, s, body) = der_read_strict(body)? else { return None };
    if !body.is_empty() {
        return None;
    }
    let mut raw = [0u8; 96];
    let (raw_r, raw_s) = raw.split_at_mut(48);
    for (val, out) in [(r, raw_r), (s, raw_s)] {
        if val.is_empty() || (val[0] & 0x80) != 0 {
            return None; // empty or negative
        }
        let mag = if val[0] == 0 {
            if val.len() == 1 {
                val
            } else if (val[1] & 0x80) == 0 {
                return None; // non-canonical leading zero
            } else {
                &val[1..]
            }
        } else {
            val
        };
        if mag.len() > 48 {
            return None;
        }
        out[48 - mag.len()..].copy_from_slice(mag);
    }
    Some(raw)
}

/// Encodes 96-byte `r || s` into DER `ECDSA-Sig-Value`.
pub fn p384_ecdsa_der_from_raw(raw: &[u8; 96]) -> Vec<u8> {
    fn der_uint(bytes: &[u8]) -> Vec<u8> {
        let skip = bytes.iter().take_while(|&&b| b == 0).count().min(bytes.len() - 1);
        let trimmed = &bytes[skip..];
        let mut c = Vec::with_capacity(trimmed.len() + 1);
        if trimmed[0] & 0x80 != 0 {
            c.push(0);
        }
        c.extend_from_slice(trimmed);
        crate::crypto::der_tlv(0x02, &c)
    }
    let mut body = der_uint(&raw[..48]);
    body.extend_from_slice(&der_uint(&raw[48..96]));
    crate::crypto::der_tlv(0x30, &body)
}

/// Verifies a DER-encoded secp384r1 ECDSA signature over `digest48` against uncompressed `pub_x963`.
pub fn p384_ecdsa_verify_der(pub_x963: &[u8], digest48: &[u8; 48], der_sig: &[u8]) -> bool {
    let Ok(pub_arr): Result<&[u8; 97], _> = pub_x963.try_into() else { return false };
    let Some(raw) = p384_ecdsa_raw_from_der(der_sig) else { return false };
    p384_ecdsa_verify(pub_arr, digest48, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        let b: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
        assert_eq!(b.len(), N * 2);
        core::array::from_fn(|i| u8::from_str_radix(core::str::from_utf8(&b[2 * i..2 * i + 2]).unwrap(), 16).unwrap())
    }

    #[test]
    fn p384_rfc6979_vector_and_der_checks() {
        // RFC 6979 A.2.6: P-384 + SHA-384, msg = "sample".
        let d = hex::<48>("6B9D3DAD2E1B8C1C05B19875B6659F4DE23C3B667BF297BA9AA47740787137D896D5724E4C70A825F872C9EA60D2EDF5");
        let exp_pub = hex::<97>(
            "04ec3a4e415b4e19a4568618029f427fa5da9a8bc4ae92e02e06aae5286b300c64def8f0ea9055866064a254515480bc138015d9b72d7d57244ea8ef9ac0c621896708a59367f9dfb9f54ca84b3f1c9db1288b231c3ae0d4fe7344fd2533264720",
        );
        let pub_key = p384_public_from_secret(&d).unwrap();
        assert_eq!(pub_key, exp_pub);

        let sig = p384_sign_rfc6979(&d, b"sample").unwrap();
        let exp_r = hex::<48>("94edbb92a5ecb8aad4736e56c691916b3f88140666ce9fa73d64c4ea95ad133c81a648152e44acf96e36dd1e80fabe46");
        let exp_s = hex::<48>("99ef4aeb15f178cea1fe40db2603138f130e740a19624526203b6351d0a3a94fa329c145786e679e7b82c71a38628ac8");
        assert_eq!(&sig[..48], &exp_r[..]);
        assert_eq!(&sig[48..96], &exp_s[..]);

        let digest = sha384(b"sample");
        assert!(p384_ecdsa_verify(&pub_key, &digest, &sig));
        let der = p384_ecdsa_der_from_raw(&sig);
        assert!(p384_ecdsa_verify_der(&pub_key, &digest, &der));

        // Reject altered digest, altered sig, trailing DER byte, off-curve point.
        let mut bad_digest = digest;
        bad_digest[0] ^= 1;
        assert!(!p384_ecdsa_verify(&pub_key, &bad_digest, &sig));
        let mut trailing_der = der.clone();
        trailing_der.push(0);
        assert!(!p384_ecdsa_verify_der(&pub_key, &digest, &trailing_der));
        let mut off_curve = pub_key;
        off_curve[96] ^= 1;
        assert!(!p384_ecdsa_verify(&off_curve, &digest, &sig));
    }

    #[test]
    fn p384_ecdh_commutes_and_rejects_off_curve() {
        let a = sha384(b"ecdh secret a");
        let b = sha384(b"ecdh secret b");
        let (pa, pb) = (p384_public_from_secret(&a).unwrap(), p384_public_from_secret(&b).unwrap());
        let ab = p384_ecdh(&a, &pb).expect("a * B");
        let ba = p384_ecdh(&b, &pa).expect("b * A");
        assert_eq!(ab, ba, "both sides reach the same shared secret");
        assert_ne!(ab, [0; 48], "the shared secret is not zero");
        assert_ne!(ab, p384_ecdh(&a, &pa).unwrap(), "another peer gives another secret");
        let mut off_curve = pb;
        off_curve[96] ^= 1;
        assert_eq!(p384_ecdh(&a, &off_curve), None, "a point off the curve is refused");
        let mut compressed = pb;
        compressed[0] = 2;
        assert_eq!(p384_ecdh(&a, &compressed), None, "only uncompressed points are taken");
        assert_eq!(p384_ecdh(&[0; 48], &pb), None, "a zero secret is refused");
        assert_eq!(p384_ecdh(&[0xFF; 48], &pb), None, "a secret at or above n is refused");
    }
}

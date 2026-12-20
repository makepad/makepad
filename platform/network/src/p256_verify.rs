//! Synchronous ECDSA verification for uncompressed SEC1 P-256 keys and DER signatures.
//! Point arithmetic here is variable-time and only for public verification inputs.
//! Signing uses the fixed-schedule scalar operations and makepad-os-net's generator multiplication.
use crate::digest::sha256_hash;

// Little-endian limbs. Field coordinates and scalars use different prime moduli.
type Uint = [u64; 4];
const ONE: Uint = [1, 0, 0, 0];
struct Modulus {
    m: Uint,
    // R² mod m and -1/m[0] mod 2^64 for Montgomery reduction (R = 2^256).
    rr: Uint,
    factor: u64,
}
const P: Modulus = Modulus {
    m: [0xffffffffffffffff, 0x00000000ffffffff, 0, 0xffffffff00000001],
    rr: [3, 0xfffffffbffffffff, 0xfffffffffffffffe, 0x00000004fffffffd],
    factor: 1,
};
const N: Modulus = Modulus {
    m: [0xf3b9cac2fc632551, 0xbce6faada7179e84, 0xffffffffffffffff, 0xffffffff00000000],
    rr: [0x83244c95be79eea2, 0x4699799c49bd6fa6, 0x2845b2392b6bec59, 0x66e12d94f3d95620],
    factor: 0xccd1c8aaee00bc4f,
};
const B: Uint = [0x3bce3c3e27d2604b, 0x651d06b0cc53b0f6, 0xb3ebbd55769886bc, 0x5ac635d8aa3a93e7];
const GX: Uint = [0xf4a13945d898c296, 0x77037d812deb33a0, 0xf8bce6e563a440f2, 0x6b17d1f2e12c4247];
const GY: Uint = [0xcbb6406837bf51f5, 0x2bce33576b315ece, 0x8ee7eb4a7c0f9e16, 0x4fe342e2fe1a7f9b];

fn uint(bytes: &[u8; 32]) -> Uint {
    std::array::from_fn(|i| u64::from_be_bytes(bytes[(3-i)*8..(4-i)*8].try_into().unwrap()))
}

fn subtract(a: Uint, b: Uint) -> (Uint, bool) {
    let mut borrow = false;
    let diff = std::array::from_fn(|i| {
        let (limb, b1) = a[i].overflowing_sub(b[i]);
        let (limb, b2) = limb.overflowing_sub(u64::from(borrow));
        borrow = b1 || b2;
        limb
    });
    (diff, borrow)
}

fn add(a: Uint, b: Uint) -> (Uint, bool) {
    let mut carry = 0;
    let sum = std::array::from_fn(|i| {
        let word = u128::from(a[i]) + u128::from(b[i]) + carry;
        carry = word >> 64;
        word as u64
    });
    (sum, carry != 0)
}

impl Modulus {
    // The input (carry * R + value) is below 2m. One subtraction suffices.
    fn reduce(&self, value: Uint, carry: bool) -> Uint {
        let (diff, borrow) = subtract(value, self.m);
        let mask = 0u64.wrapping_sub(u64::from(carry | !borrow));
        std::array::from_fn(|i| (diff[i] & mask) | (value[i] & !mask))
    }

    fn add(&self, a: Uint, b: Uint) -> Uint {
        let (sum, carry) = add(a, b);
        self.reduce(sum, carry)
    }

    fn sub(&self, a: Uint, b: Uint) -> Uint {
        let (diff, borrow) = subtract(a, b);
        if borrow { add(diff, self.m).0 } else { diff }
    }

    // Multiply two reduced operands, then cancel one low limb per step with
    // a multiple of m. The final division by R is just taking limbs 4..9.
    fn mul(&self, a: Uint, b: Uint) -> Uint {
        let mut t = [0u64; 9];
        for (i, ai) in a.into_iter().enumerate() {
            let mut carry = 0u128;
            for (j, bj) in b.into_iter().enumerate() {
                let v = u128::from(ai) * u128::from(bj) + u128::from(t[i+j]) + carry;
                t[i+j] = v as u64;
                carry = v >> 64;
            }
            t[i+4] = carry as u64;
        }
        for i in 0..4 {
            let q = t[i].wrapping_mul(self.factor);
            let mut carry = 0u128;
            for (j, mj) in self.m.into_iter().enumerate() {
                let v = u128::from(q) * u128::from(mj) + u128::from(t[i+j]) + carry;
                t[i+j] = v as u64;
                carry = v >> 64;
            }
            for limb in &mut t[i+4..] {
                let v = u128::from(*limb) + carry;
                *limb = v as u64;
                carry = v >> 64;
            }
        }
        self.reduce(t[4..8].try_into().unwrap(), t[8] != 0)
    }

    fn mont(&self, a: Uint) -> Uint { self.mul(a, self.rr) }
    fn square(&self, a: Uint) -> Uint { self.mul(a, a) }

    // Fermat inversion of a nonzero Montgomery residue.
    fn inverse(&self, a: Uint) -> Uint {
        let exponent = subtract(self.m, [2,0,0,0]).0;
        let mut result = self.mont(ONE);
        for i in (0..256).rev() {
            result = self.square(result);
            if bit(&exponent, i) != 0 { result = self.mul(result, a); }
        }
        result
    }
}

fn bit(value: &Uint, i: usize) -> usize { ((value[i / 64] >> (i % 64)) & 1) as usize }

#[derive(Clone, Copy)]
struct Point { x: Uint, y: Uint, z: Uint }

impl Point {
    const INFINITY: Self = Self { x: [0; 4], y: [0; 4], z: [0; 4] };

    fn affine(x: Uint, y: Uint) -> Self {
        Self { x: P.mont(x), y: P.mont(y), z: P.mont(ONE) }
    }

    fn on_curve(&self) -> bool {
        let x3 = P.mul(P.square(self.x), self.x);
        let three_x = P.add(self.x, P.add(self.x, self.x));
        P.square(self.y) == P.add(P.sub(x3, three_x), P.mont(B))
    }

    // Jacobian doubling for a = -3. An infinite input has z = 0 and stays infinite.
    fn double(self) -> Self {
        let delta = P.square(self.z);
        let gamma = P.square(self.y);
        let beta = P.mul(self.x, gamma);
        let slope = P.mul(P.sub(self.x, delta), P.add(self.x, delta));
        let alpha = P.add(slope, P.add(slope, slope));
        let two_beta = P.add(beta, beta);
        let four_beta = P.add(two_beta, two_beta);
        let x = P.sub(P.square(alpha), P.add(four_beta, four_beta));
        let gamma2 = P.square(gamma);
        let two_gamma2 = P.add(gamma2, gamma2);
        let four_gamma2 = P.add(two_gamma2, two_gamma2);
        let y = P.sub(P.mul(alpha, P.sub(four_beta, x)), P.add(four_gamma2, four_gamma2));
        let yz = P.mul(self.y, self.z);
        Self { x, y, z: P.add(yz, yz) }
    }

    fn add(self, other: Self) -> Self {
        if self.z == [0;4] { return other }
        if other.z == [0;4] { return self }
        let z1sq = P.square(self.z);
        let z2sq = P.square(other.z);
        let u1 = P.mul(self.x, z2sq);
        let u2 = P.mul(other.x, z1sq);
        let s1 = P.mul(self.y, P.mul(other.z, z2sq));
        let s2 = P.mul(other.y, P.mul(self.z, z1sq));
        if u1 == u2 { return if s1 == s2 { self.double() } else { Self::INFINITY }; }
        let h = P.sub(u2, u1);
        let r = P.sub(s2, s1);
        let hh = P.square(h);
        let hhh = P.mul(h, hh);
        let v = P.mul(u1, hh);
        let x = P.sub(P.sub(P.square(r), hhh), P.add(v, v));
        let y = P.sub(P.mul(r, P.sub(v, x)), P.mul(s1, hhh));
        Self { x, y, z: P.mul(h, P.mul(self.z, other.z)) }
    }
}

fn scalar(input: &mut &[u8]) -> Option<Uint> {
    let (&[tag, len], rest) = input.split_first_chunk()?;
    if tag != 2 { return None }
    let (bytes, tail) = rest.split_at_checked(len as usize)?;
    let (&first, remaining) = bytes.split_first()?;
    if first >= 128 { return None }
    let magnitude = if first == 0 {
        if *remaining.first()? < 128 { return None }
        remaining
    } else { bytes };
    let mut padded = [0;32];
    padded.get_mut(32usize.checked_sub(magnitude.len())?..)?.copy_from_slice(magnitude);
    let value = uint(&padded);
    *input = tail;
    (value != [0;4] && subtract(value, N.m).1).then_some(value)
}

/// Fleet proof IDs include the ECDSA r value. Two connections in the same
/// second sign identical messages and must use fresh nonces (FIPS 186-5 §6).
#[cfg(all(not(target_arch = "wasm32"), any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
pub(crate) fn sign_randomized(d: &[u8; 32], msg: &[u8]) -> std::io::Result<[u8; 64]> {
    use makepad_os_net::crypto;
    let secret = uint(d);
    let zero = |x: Uint| x.into_iter().fold(0, |a, b| a | b) == 0;
    if zero(secret) || !subtract(secret, N.m).1 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid P-256 private key"));
    }
    let e = N.reduce(uint(&crypto::sha256(msg)), false);
    loop {
        let mut nonce = [0; 32];
        crate::blocking_http::secure_random(&mut nonce)?;
        let Some(point) = crypto::p256_public_from_secret(&nonce) else { continue };
        let r = N.reduce(uint(point[1..33].try_into().unwrap()), false);
        let inv = N.inverse(N.mont(uint(&nonce)));
        let s = N.mul(inv, N.add(e, N.mul(N.mont(r), secret)));
        if zero(r) || zero(s) { continue; }
        let mut sig = [0; 64];
        for (out, limb) in sig.chunks_exact_mut(8).zip(r.iter().rev().chain(s.iter().rev())) {
            out.copy_from_slice(&limb.to_be_bytes());
        }
        return Ok(sig);
    }
}

/// Verify a canonical DER ECDSA-SHA256 signature with an uncompressed P-256 public key.
pub fn verify_p256_sha256(public_point: &[u8], msg: &[u8], sig_der: &[u8]) -> bool {
    let Some((&4, coords)) = public_point.split_first() else { return false };
    let Some((x, y)) = coords.split_first_chunk() else { return false };
    let Ok(y) = y.try_into() else { return false };
    let (x, y) = (uint(x), uint(y));
    if !subtract(x, P.m).1 || !subtract(y, P.m).1 { return false }
    let Some((&[0x30, len], mut seq)) = sig_der.split_first_chunk() else { return false };
    if len > 70 || usize::from(len) != seq.len() { return false }
    let (Some(r), Some(s)) = (scalar(&mut seq), scalar(&mut seq)) else { return false };
    let q = Point::affine(x, y);
    if !seq.is_empty() || !q.on_curve() { return false }

    let e = N.reduce(uint(&sha256_hash(msg)), false);
    let w = N.inverse(N.mont(s));
    // Multiplying a plain integer by a Montgomery residue returns a plain integer.
    let u = N.mul(e, w);
    let v = N.mul(r, w);
    let g = Point::affine(GX, GY);
    let table = [Point::INFINITY, q, g, g.add(q)];
    let mut sum = Point::INFINITY;
    for i in (0..256).rev() {
        sum = sum.double();
        let digit = 2 * bit(&u, i) + bit(&v, i);
        if digit != 0 { sum = sum.add(table[digit]); }
    }
    if sum.z == [0;4] { return false }
    let affine_x = P.mul(sum.x, P.square(P.inverse(sum.z)));
    N.reduce(P.mul(affine_x, ONE), false) == r
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod tests {
    use super::*;
    use crate::{digest::hmac_sha256, tls};

    #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
    #[test]
    fn fresh_fleet_signatures_verify_in_both_implementations() {
        let key = tls::generate_p256().unwrap();
        let point = key[..65].try_into().unwrap();
        let sign = || crate::fleet::id::sign(&key, b"same second").unwrap();
        let pair = [sign(), sign()];
        assert_ne!(pair[0][..32], pair[1][..32]);
        for sig in pair {
            assert!(makepad_os_net::crypto::p256_verify(point, b"same second", &sig));
            assert!(verify_p256_sha256(point, b"same second", &tls::x509::ecdsa_sig_from_raw(&sig)));
        }
        assert!(sign_randomized(&[0; 32], b"bad key").is_err());
    }

    #[test]
    fn p256_verify_matches_os_crypto_500_rounds() {
        for round in 0..500 {
            let key = tls::generate_p256().unwrap();
            let mut msg = vec![0; 1 + round % 96];
            tls::os_random(&mut msg).unwrap();
            let mut sig = tls::sign_p256_sha256(&key, &msg).unwrap();
            let mut point: [u8; 65] = key[..65].try_into().unwrap();
            assert!(verify_p256_sha256(&point, &msg, &sig), "OS signature {round}");
            let flip = |bytes: &mut [u8]| {
                let index = round % bytes.len();
                bytes[index] ^= 1 << (round % 8);
            };
            flip(&mut point);
            assert!(!verify_p256_sha256(&point, &msg, &sig));
            flip(&mut point);
            flip(&mut msg);
            assert!(!verify_p256_sha256(&point, &msg, &sig));
            flip(&mut msg);
            flip(&mut sig);
            assert!(!verify_p256_sha256(&point, &msg, &sig));
        }
    }

    #[test]
    fn p256_verify_rejects_malformed_der_and_invalid_curve_points() {
        // RFC 6979 A.2.5, SHA-256, message "sample". Both INTEGERs need sign padding.
        let mut point = tls::from_hex::<65>(concat!("04",
            "60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB6",
            "7903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299")).unwrap();
        let sig = tls::from_hex::<72>(concat!("3046022100",
            "EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716",
            "022100F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8")).unwrap();
        let verifies = |p: &[u8], s: &[u8]| verify_p256_sha256(p, b"sample", s);
        assert!(verifies(&point, &sig));
        assert!(!verifies(&[0], &sig));
        let mut off_curve = point;
        off_curve[1..].fill(0);
        assert!(!verifies(&off_curve, &sig));
        off_curve[1..33].fill(0xff);
        assert!(!verifies(&off_curve, &sig));
        let n = tls::from_hex::<33>("00FFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551").unwrap();
        let mut overlong = vec![0];
        overlong.extend_from_slice(&sig[4..37]);
        // Exercise the parser directly too: an invalid numeric signature alone could mask
        // a decoder that silently accepted non-canonical or out-of-range integers.
        for value in [&[0][..], &n, &overlong, &sig[5..37], &[], &[0, 1]] {
            let mut integer = vec![2, value.len() as u8];
            integer.extend_from_slice(value);
            assert!(scalar(&mut integer.as_slice()).is_none());
            for (r, s) in [(&integer[..], &sig[37..]), (&sig[2..37], &integer[..])] {
                let der = [&[0x30, (r.len() + s.len()) as u8], r, s].concat();
                assert!(!verifies(&point, &der));
            }
        }
        let mut trailing = sig.to_vec();
        trailing.push(0);
        assert!(!verifies(&point, &trailing));
        point[0] = 3;
        assert!(!verifies(&point, &sig));
        // RFC 4231 case 1.
        assert_eq!(hmac_sha256(&[0x0b; 20], b"Hi There"), tls::from_hex::<32>(
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").unwrap());
    }
}

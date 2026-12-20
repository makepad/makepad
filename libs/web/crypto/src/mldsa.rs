//! ML-DSA (FIPS 204). The private key is the 32-byte seed `xi`.

use crate::keccak::{shake, Sponge};

const Q: i64 = 8380417;
const D: u32 = 13;
// FIPS 204 Appendix C, Table 3. Finish the full schedule even after
// acceptance and expose only a single success or failure at the boundary.
const BOUNDED_BYTES: usize = 481;
const CHALLENGE_BYTES: usize = 221;
const SIGN_ATTEMPTS: usize = 814;
type Poly = [i32; 256];
const ZERO: Poly = [0; 256];

#[derive(Clone, Copy)]
pub(crate) struct Params {
    k: usize,
    l: usize,
    eta: i32,
    tau: usize,
    /// The length of the commitment hash in bytes.
    lambda: usize,
    gamma1: i32,
    gamma2: i32,
    omega: usize,
}
pub(crate) const MLDSA44: Params =
    Params { k: 4, l: 4, eta: 2, tau: 39, lambda: 32, gamma1: 1 << 17, gamma2: (8380417 - 1) / 88, omega: 80 };
pub(crate) const MLDSA65: Params =
    Params { k: 6, l: 5, eta: 4, tau: 49, lambda: 48, gamma1: 1 << 19, gamma2: (8380417 - 1) / 32, omega: 55 };
pub(crate) const MLDSA87: Params =
    Params { k: 8, l: 7, eta: 2, tau: 60, lambda: 64, gamma1: 1 << 19, gamma2: (8380417 - 1) / 32, omega: 75 };

impl Params {
    pub(crate) fn public_len(self) -> usize {
        32 + 320 * self.k
    }
    fn gamma1_bits(self) -> usize {
        self.gamma1.trailing_zeros() as usize + 1
    }
    fn eta_bits(self) -> usize {
        if self.eta == 2 {
            3
        } else {
            4
        }
    }
    fn signature_len(self) -> usize {
        self.lambda + self.l * 32 * self.gamma1_bits() + self.omega + self.k
    }
    /// The expanded private key of FIPS 204, as PKCS#8 may carry it.
    pub(crate) fn expanded_len(self) -> usize {
        128 + 32 * self.eta_bits() * (self.k + self.l) + 416 * self.k
    }
}

/// `1753^(BitRev8(i))`.
const fn zetas() -> [i32; 256] {
    let mut out = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut e = (i as u8).reverse_bits();
        let (mut base, mut v) = (1753i64, 1i64);
        while e > 0 {
            if e & 1 == 1 {
                v = v * base % Q;
            }
            base = base * base % Q;
            e >>= 1;
        }
        out[i] = v as i32;
        i += 1;
    }
    out
}
const ZETAS: [i32; 256] = zetas();

fn reduce(x: i64) -> i32 {
    let rem = x % Q;
    (rem + ((rem >> 63) & Q)) as i32
}
fn mul(a: i32, b: i32) -> i32 {
    reduce(i64::from(a) * i64::from(b))
}
fn ntt(mut w: Poly) -> Poly {
    let mut m = 0;
    let mut len = 128;
    while len >= 1 {
        for start in (0..256).step_by(2 * len) {
            m += 1;
            for j in start..start + len {
                let t = mul(ZETAS[m], w[j + len]);
                w[j + len] = reduce(i64::from(w[j]) - i64::from(t));
                w[j] = reduce(i64::from(w[j]) + i64::from(t));
            }
        }
        len /= 2;
    }
    w
}
fn inverse_ntt(mut w: Poly) -> Poly {
    let mut m = 256;
    let mut len = 1;
    while len < 256 {
        for start in (0..256).step_by(2 * len) {
            m -= 1;
            for j in start..start + len {
                let t = w[j];
                w[j] = reduce(i64::from(t) + i64::from(w[j + len]));
                w[j + len] = mul(reduce(-i64::from(ZETAS[m])), reduce(i64::from(t) - i64::from(w[j + len])));
            }
        }
        len *= 2;
    }
    w.map(|x| mul(x, 8347681))
}
fn pointwise(a: &Poly, b: &Poly) -> Poly {
    core::array::from_fn(|i| mul(a[i], b[i]))
}
fn add(a: &Poly, b: &Poly) -> Poly {
    core::array::from_fn(|i| reduce(i64::from(a[i]) + i64::from(b[i])))
}
fn sub(a: &Poly, b: &Poly) -> Poly {
    core::array::from_fn(|i| reduce(i64::from(a[i]) - i64::from(b[i])))
}
/// The representative in `(-q/2, q/2]` of a residue.
fn centre(x: i32) -> i32 {
    x - Q as i32 * i32::from(i64::from(x) > Q / 2)
}
fn exceeds(v: &[Poly], bound: i32) -> bool {
    v.iter().flatten().fold(false, |over, &x| over | (centre(x).abs() >= bound))
}
/// High and low parts of a residue with respect to `2 gamma2`.
fn decompose(r: i32, gamma2: i32) -> (i32, i32) {
    // gamma2 is public. Use a constant divisor on both parameter sets.
    let shifted = r + gamma2 - 1;
    let high = if gamma2 == MLDSA44.gamma2 {
        shifted / (2 * MLDSA44.gamma2)
    } else {
        shifted / (2 * MLDSA65.gamma2)
    };
    let top = high * (2 * gamma2);
    let wrap = i32::from(top == Q as i32 - 1);
    (high & (wrap - 1), r - top - wrap)
}

/// Exchange one word without addressing memory by a sampled index. A
/// position outside the slice selects nothing (a rejected sample).
fn exchange<'a>(words: impl IntoIterator<Item = &'a mut i32>, position: usize, value: i32) -> i32 {
    let mut old = 0;
    for (i, dst) in words.into_iter().enumerate() {
        let mask = -std::hint::black_box(i32::from(i == position));
        old |= *dst & mask;
        *dst ^= (*dst ^ value) & mask;
    }
    old
}

/// Appends `bits` bits of each value, little-endian.
fn pack(out: &mut Vec<u8>, values: impl IntoIterator<Item = i32>, bits: usize) {
    let (mut acc, mut have) = (0u64, 0);
    for x in values {
        acc |= (x as u64) << have;
        have += bits;
        while have >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            have -= 8;
        }
    }
}
fn unpack(bytes: &[u8], bits: usize) -> Poly {
    let (mut acc, mut have, mut at) = (0u64, 0, 0);
    core::array::from_fn(|_| {
        while have < bits {
            acc |= u64::from(bytes[at]) << have;
            at += 1;
            have += 8;
        }
        let v = acc & ((1 << bits) - 1);
        acc >>= bits;
        have -= bits;
        v as i32
    })
}

/// Rejection here depends only on the public key prefix rho.
fn matrix(p: Params, rho: &[u8]) -> Vec<Vec<Poly>> {
    let entry = |r: usize, s: usize| {
        let mut xof = Sponge::shake(128);
        xof.absorb(rho);
        xof.absorb(&[s as u8, r as u8]);
        let mut out = ZERO;
        let mut n = 0;
        let mut chunk = [0; 3];
        while n < 256 {
            xof.squeeze_into(&mut chunk);
            let v = i32::from(chunk[0]) | i32::from(chunk[1]) << 8 | i32::from(chunk[2] & 0x7f) << 16;
            if i64::from(v) < Q {
                out[n] = v;
                n += 1;
            }
        }
        out
    };
    (0..p.k).map(|r| (0..p.l).map(|s| entry(r, s)).collect()).collect()
}
/// The matrix times a transformed vector, still transformed.
fn apply(a: &[Vec<Poly>], v: &[Poly]) -> Vec<Poly> {
    a.iter().map(|row| row.iter().zip(v).fold(ZERO, |acc, (a, v)| add(&acc, &pointwise(a, v)))).collect()
}
/// A polynomial with coefficients in `[-eta, eta]`.
fn bounded(seed: &[u8], nonce: usize, eta: i32) -> (Poly, bool) {
    let samples = shake(256, &[seed, &(nonce as u16).to_le_bytes()], BOUNDED_BYTES);
    let mut out = ZERO;
    let mut n = 0;
    for byte in samples {
        for half in [byte & 15, byte >> 4] {
            let half = i32::from(half);
            let (valid, value) = match eta {
                2 => (half < 15, 2 - half % 5),
                _ => (half < 9, 4 - half),
            };
            // A rejected value is overwritten by the next accepted value.
            exchange(&mut out, n, reduce(value.into()));
            n += valid as usize;
        }
    }
    (out, n >= 256)
}

struct Keys {
    rho: Vec<u8>,
    key: Vec<u8>,
    a: Vec<Vec<Poly>>,
    s1: Vec<Poly>,
    s2: Vec<Poly>,
    t1: Vec<Poly>,
    t0: Vec<Poly>,
}
fn expand(p: Params, seed: &[u8]) -> (Keys, bool) {
    let h = shake(256, &[seed, &[p.k as u8, p.l as u8]], 128);
    let (rho, rest) = h.split_at(32);
    let (secret, key) = rest.split_at(64);
    let a = matrix(p, rho);
    let mut complete = true;
    let mut sample = |nonce| {
        let (poly, valid) = bounded(secret, nonce, p.eta);
        complete &= valid;
        poly
    };
    let s1: Vec<Poly> = (0..p.l).map(&mut sample).collect();
    let s2: Vec<Poly> = (p.l..p.l + p.k).map(sample).collect();
    let hat: Vec<Poly> = s1.iter().map(|f| ntt(*f)).collect();
    let (mut t1, mut t0) = (vec![], vec![]);
    for (product, s2) in apply(&a, &hat).into_iter().zip(&s2) {
        let t = add(&inverse_ntt(product), s2);
        // Power2Round: the low part in (-2^12, 2^12].
        let low = t.map(|x| {
            let r = x & ((1 << D) - 1);
            r - (i32::from(r > 1 << (D - 1)) << D)
        });
        t1.push(core::array::from_fn(|i| (t[i] - low[i]) >> D));
        t0.push(low.map(|x| reduce(x.into())));
    }
    (Keys { rho: rho.to_vec(), key: key.to_vec(), a, s1, s2, t1, t0 }, complete)
}
fn encode_public(rho: &[u8], t1: &[Poly]) -> Vec<u8> {
    let mut out = rho.to_vec();
    for f in t1 {
        pack(&mut out, *f, 10);
    }
    out
}
pub(crate) fn public(p: Params, seed: &[u8]) -> Option<Vec<u8>> {
    let (keys, complete) = expand(p, seed);
    complete.then_some(encode_public(&keys.rho, &keys.t1))
}
/// The expanded private key `rho || K || tr || s1 || s2 || t0`.
pub(crate) fn expanded(p: Params, seed: &[u8]) -> Option<Vec<u8>> {
    let (keys, complete) = expand(p, seed);
    let tr = shake(256, &[&encode_public(&keys.rho, &keys.t1)], 64);
    let mut out = [keys.rho.clone(), keys.key.clone(), tr].concat();
    for f in keys.s1.iter().chain(&keys.s2) {
        pack(&mut out, f.map(|x| p.eta - centre(x)), p.eta_bits());
    }
    for f in &keys.t0 {
        pack(&mut out, f.map(|x| (1 << (D - 1)) - centre(x)), D as usize);
    }
    complete.then_some(out)
}

/// `H(tr || M')` for a pure (not pre-hashed) message with a context.
fn message_hash(tr: &[u8], message: &[u8], context: &[u8]) -> Vec<u8> {
    shake(256, &[tr, &[0, context.len() as u8], context, message], 64)
}
fn challenge(p: Params, seed: &[u8]) -> (Poly, bool) {
    let samples = shake(256, &[seed], CHALLENGE_BYTES);
    let mut signs = u64::from_le_bytes(samples[..8].try_into().unwrap());
    let mut c = ZERO;
    let mut cursor = 0;
    let mut complete = true;
    for i in 256 - p.tau..256 {
        let mut j = 0;
        let mut next = 0;
        for (index, &sample) in samples[8..].iter().enumerate() {
            let take = (index >= cursor) & (usize::from(sample) <= i) & (next == 0);
            let mask = 0usize.wrapping_sub(std::hint::black_box(take as usize));
            next |= (index + 1) & mask;
            j |= usize::from(sample) & mask;
        }
        complete &= next != 0;
        cursor = next;
        let sign = 1 + (signs & 1) as i32 * (Q as i32 - 2);
        // Until this step c[i] is zero. When j == i, exchange writes
        // the sign there and returns zero.
        let previous = exchange(&mut c, j, sign);
        c[i] |= previous;
        signs >>= 1;
    }
    (c, complete)
}
fn commitment(p: Params, mu: &[u8], w1: &[Poly]) -> Vec<u8> {
    let bits = if p.gamma2 == (Q as i32 - 1) / 88 { 6 } else { 4 };
    let mut packed = Vec::new();
    for f in w1 {
        pack(&mut packed, *f, bits);
    }
    shake(256, &[mu, &packed], p.lambda)
}

/// Hedged signing; `context` is at most 255 bytes.
pub(crate) fn sign(p: Params, seed: &[u8], message: &[u8], context: &[u8], random: &[u8; 32]) -> Option<Vec<u8>> {
    let (keys, mut complete) = expand(p, seed);
    let tr = shake(256, &[&encode_public(&keys.rho, &keys.t1)], 64);
    let mu = message_hash(&tr, message, context);
    let nonce_seed = shake(256, &[&keys.key, random, &mu], 64);
    let transform = |v: &[Poly]| v.iter().map(|f| ntt(*f)).collect::<Vec<_>>();
    let (s1, s2, t0) = (transform(&keys.s1), transform(&keys.s2), transform(&keys.t0));
    let beta = p.tau as i32 * p.eta;
    let mut signature = vec![0; p.signature_len()];
    let mut accepted = false;
    for attempt in 0..SIGN_ATTEMPTS {
        let kappa = (attempt * p.l) as u16;
        let y: Vec<Poly> = (0..p.l)
            .map(|r| {
                let bits = p.gamma1_bits();
                let v = shake(256, &[&nonce_seed, &(kappa + r as u16).to_le_bytes()], 32 * bits);
                unpack(&v, bits).map(|z| reduce(i64::from(p.gamma1 - z)))
            })
            .collect();
        let w: Vec<Poly> = apply(&keys.a, &transform(&y)).into_iter().map(inverse_ntt).collect();
        let w1: Vec<Poly> = w.iter().map(|f| f.map(|x| decompose(x, p.gamma2).0)).collect();
        let c_seed = commitment(p, &mu, &w1);
        let (challenge, valid) = challenge(p, &c_seed);
        complete &= valid;
        let c = ntt(challenge);
        let z: Vec<Poly> = y.iter().zip(&s1).map(|(y, s)| add(y, &inverse_ntt(pointwise(&c, s)))).collect();
        let rest: Vec<Poly> = w.iter().zip(&s2).map(|(w, s)| sub(w, &inverse_ntt(pointwise(&c, s)))).collect();
        let low_too_big =
            rest.iter().flatten().fold(false, |over, &x| over | (decompose(x, p.gamma2).1.abs() >= p.gamma2 - beta));
        let ct0: Vec<Poly> = t0.iter().map(|t| inverse_ntt(pointwise(&c, t))).collect();
        let mut positions = vec![0; p.omega];
        let mut counts = vec![0; p.k];
        let mut at = 0;
        for (i, (rest, ct0)) in rest.iter().zip(&ct0).enumerate() {
            let with = add(rest, ct0);
            for j in 0..256 {
                let set = decompose(with[j], p.gamma2).0 != decompose(rest[j], p.gamma2).0;
                let slot = at | 0usize.wrapping_sub(!set as usize);
                exchange(&mut positions, slot, j as i32);
                at += set as usize;
            }
            counts[i] = at as u8;
        }
        let reject = exceeds(&z, p.gamma1 - beta) | low_too_big | exceeds(&ct0, p.gamma2) | (at > p.omega);
        let mut candidate = c_seed;
        for f in &z {
            pack(&mut candidate, f.map(|x| p.gamma1 - centre(x)), p.gamma1_bits());
        }
        candidate.extend(positions.into_iter().map(|pos| pos as u8));
        candidate.extend_from_slice(&counts);
        let mask = 0u8.wrapping_sub(std::hint::black_box((!accepted & !reject) as u8));
        for (dst, src) in signature.iter_mut().zip(candidate) {
            *dst |= src & mask;
        }
        accepted |= !reject;
    }
    (complete & accepted).then_some(signature)
}
fn unpack_hints(p: Params, packed: &[u8]) -> Option<Vec<[bool; 256]>> {
    let mut at = 0;
    let mut out = vec![[false; 256]; p.k];
    for (i, hint) in out.iter_mut().enumerate() {
        let end = usize::from(packed[p.omega + i]);
        if end < at || end > p.omega {
            return None;
        }
        for j in at..end {
            if j > at && packed[j - 1] >= packed[j] {
                return None;
            }
            hint[usize::from(packed[j])] = true;
        }
        at = end;
    }
    packed[at..p.omega].iter().all(|&b| b == 0).then_some(out)
}
pub(crate) fn verify(p: Params, public: &[u8], message: &[u8], context: &[u8], signature: &[u8]) -> bool {
    if public.len() != p.public_len() || signature.len() != p.signature_len() {
        return false;
    }
    let (rho, t1) = public.split_at(32);
    let (c_seed, rest) = signature.split_at(p.lambda);
    let (z, hints) = rest.split_at(p.l * 32 * p.gamma1_bits());
    let z: Vec<Poly> = z
        .chunks_exact(32 * p.gamma1_bits())
        .map(|c| unpack(c, p.gamma1_bits()).map(|v| reduce(i64::from(p.gamma1 - v))))
        .collect();
    let Some(hints) = unpack_hints(p, hints) else { return false };
    if exceeds(&z, p.gamma1 - p.tau as i32 * p.eta) {
        return false;
    }
    let mu = message_hash(&shake(256, &[public], 64), message, context);
    let (challenge, valid) = challenge(p, c_seed);
    if !valid { return false; }
    let c = ntt(challenge);
    let hat: Vec<Poly> = z.iter().map(|f| ntt(*f)).collect();
    let az = apply(&matrix(p, rho), &hat);
    let groups = (Q as i32 - 1) / (2 * p.gamma2);
    let w1: Vec<Poly> = az
        .iter()
        .zip(t1.chunks_exact(320))
        .zip(&hints)
        .map(|((az, t1), hint)| {
            let shifted = ntt(unpack(t1, 10).map(|x| reduce(i64::from(x) << D)));
            let w = inverse_ntt(sub(az, &pointwise(&c, &shifted)));
            core::array::from_fn(|i| {
                let (high, low) = decompose(w[i], p.gamma2);
                match hint[i] {
                    true if low > 0 => (high + 1) % groups,
                    true => (high + groups - 1) % groups,
                    false => high,
                }
            })
        })
        .collect();
    commitment(p, &mu, &w1) == c_seed
}

#[test]
fn masked_exchange_visits_every_slot_in_order() {
    // Includes both rejected samples and a full hint buffer.
    for index in (0..=256).chain([usize::MAX]) {
        let mut words = [7; 256];
        let mut visits = 0;
        let slots = words.iter_mut().enumerate().map(|(i, v)| {
            assert_eq!(i, visits);
            visits += 1;
            v
        });
        let old = exchange(slots, index, 9);
        assert_eq!(visits, 256);
        assert_eq!(old, if index < 256 { 7 } else { 0 });
        for (i, &v) in words.iter().enumerate() {
            assert_eq!(v, if i == index { 9 } else { 7 });
        }
    }
}

#[test]
fn challenge_known_answers_and_rounding_boundaries() {
    // Independent SHA-256 of SampleInBall's signed byte coefficients for seed 00..1f.
    let seed: Vec<u8> = (0..32).collect();
    for (p, expected) in [
        (MLDSA44, [151, 100, 216, 31, 78, 161, 178, 88, 87, 136, 123, 71, 56, 32, 7, 211,
                   57, 76, 18, 89, 221, 55, 8, 200, 103, 34, 126, 62, 226, 212, 202, 244]),
        (MLDSA65, [174, 226, 78, 72, 13, 13, 167, 184, 100, 34, 247, 37, 76, 133, 215, 29,
                   119, 12, 39, 0, 73, 39, 99, 80, 84, 94, 49, 97, 77, 140, 48, 6]),
        (MLDSA87, [35, 34, 63, 251, 204, 244, 187, 16, 119, 191, 201, 105, 213, 107, 46, 157,
                   71, 224, 201, 14, 142, 53, 215, 210, 93, 123, 155, 3, 131, 187, 17, 33]),
    ] {
        let (c, complete) = challenge(p, &seed);
        assert!(complete);
        assert_eq!(crate::digest(crate::HashAlg::Sha256, &c.map(|x| centre(x) as u8)), expected);
        let d = p.gamma2;
        assert_eq!(decompose(d, d), (0, d));
        assert_eq!(decompose(d + 1, d), (1, 1 - d));
        assert_eq!(decompose(Q as i32 - d, d), (0, -d));
        assert_eq!(decompose(Q as i32 - 1, d), (0, -1));
    }
}

//! ML-KEM (FIPS 203). The private key is the 64-byte seed `d || z`.

use crate::keccak::{sha3, shake, Sponge};

const Q: u32 = 3329;
type Poly = [u16; 256];
const ZERO: Poly = [0; 256];

#[derive(Clone, Copy)]
pub(crate) struct Params {
    k: usize,
    eta1: usize,
    du: usize,
    dv: usize,
}
pub(crate) const MLKEM512: Params = Params { k: 2, eta1: 3, du: 10, dv: 4 };
pub(crate) const MLKEM768: Params = Params { k: 3, eta1: 2, du: 10, dv: 4 };
pub(crate) const MLKEM1024: Params = Params { k: 4, eta1: 2, du: 11, dv: 5 };

impl Params {
    pub(crate) fn public_len(self) -> usize {
        384 * self.k + 32
    }
    pub(crate) fn ciphertext_len(self) -> usize {
        32 * (self.du * self.k + self.dv)
    }
    /// The expanded decapsulation key of FIPS 203, as PKCS#8 may carry it.
    pub(crate) fn expanded_len(self) -> usize {
        768 * self.k + 96
    }
}

/// `17^(BitRev7(i))` and `17^(2 BitRev7(i) + 1)` for the NTT and its base multiplications.
const fn powers(odd: bool) -> [u16; 128] {
    let mut out = [0; 128];
    let mut i = 0;
    while i < 128 {
        let rev = (i as u8).reverse_bits() >> 1;
        let e = if odd { 2 * rev as u32 + 1 } else { rev as u32 };
        let mut v = 1u32;
        let mut j = 0;
        while j < e {
            v = v * 17 % Q;
            j += 1;
        }
        out[i] = v as u16;
        i += 1;
    }
    out
}
const ZETAS: [u16; 128] = powers(false);
const GAMMAS: [u16; 128] = powers(true);

fn add(a: u16, b: u16) -> u16 {
    ((u32::from(a) + u32::from(b)) % Q) as u16
}
fn sub(a: u16, b: u16) -> u16 {
    ((u32::from(a) + Q - u32::from(b)) % Q) as u16
}
fn mul(a: u16, b: u16) -> u16 {
    (u32::from(a) * u32::from(b) % Q) as u16
}
fn ntt(f: &mut Poly) {
    let mut i = 1;
    let mut len = 128;
    while len >= 2 {
        for start in (0..256).step_by(2 * len) {
            let z = ZETAS[i];
            i += 1;
            for j in start..start + len {
                let t = mul(z, f[j + len]);
                f[j + len] = sub(f[j], t);
                f[j] = add(f[j], t);
            }
        }
        len /= 2;
    }
}
fn inverse_ntt(f: &mut Poly) {
    let mut i = 127;
    let mut len = 2;
    while len <= 128 {
        for start in (0..256).step_by(2 * len) {
            let z = ZETAS[i];
            i -= 1;
            for j in start..start + len {
                let t = f[j];
                f[j] = add(t, f[j + len]);
                f[j + len] = mul(z, sub(f[j + len], t));
            }
        }
        len *= 2;
    }
    for x in f {
        *x = mul(*x, 3303);
    }
}
/// `out += a * b` for two transformed polynomials.
fn accumulate(out: &mut Poly, a: &Poly, b: &Poly) {
    for i in 0..128 {
        let (a0, a1, b0, b1) = (a[2 * i], a[2 * i + 1], b[2 * i], b[2 * i + 1]);
        out[2 * i] = add(out[2 * i], add(mul(a0, b0), mul(mul(a1, b1), GAMMAS[i])));
        out[2 * i + 1] = add(out[2 * i + 1], add(mul(a0, b1), mul(a1, b0)));
    }
}
fn add_poly(a: &mut Poly, b: &Poly) {
    for (a, b) in a.iter_mut().zip(b) {
        *a = add(*a, *b);
    }
}
/// Appends `d` bits of each coefficient, little-endian.
fn encode(out: &mut Vec<u8>, f: &Poly, d: usize) {
    let (mut acc, mut have) = (0u32, 0);
    for &x in f {
        acc |= u32::from(x) << have;
        have += d;
        while have >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            have -= 8;
        }
    }
}
fn decode(bytes: &[u8], d: usize) -> Poly {
    let (mut acc, mut have, mut at) = (0u32, 0, 0);
    core::array::from_fn(|_| {
        while have < d {
            acc |= u32::from(bytes[at]) << have;
            at += 1;
            have += 8;
        }
        let v = acc & ((1 << d) - 1);
        acc >>= d;
        have -= d;
        v as u16
    })
}
fn compress(f: &Poly, d: usize) -> Poly {
    // Division by q as a fixed multiplication: coefficients here can be secret.
    const RECIPROCAL: u64 = (1 << 40) / Q as u64 + 1;
    f.map(|x| {
        let n = (u64::from(x) << d) + u64::from(Q / 2);
        (((n * RECIPROCAL) >> 40) & ((1 << d) - 1)) as u16
    })
}
fn decompress(f: &Poly, d: usize) -> Poly {
    f.map(|x| ((u32::from(x) * Q + (1 << (d - 1))) >> d) as u16)
}
/// The rejection schedule depends only on the public matrix seed rho.
fn sample_ntt(rho: &[u8], a: u8, b: u8) -> Poly {
    let mut xof = Sponge::shake(128);
    xof.absorb(rho);
    xof.absorb(&[a, b]);
    let mut out = ZERO;
    let mut n = 0;
    let mut chunk = [0; 3];
    while n < 256 {
        xof.squeeze_into(&mut chunk);
        let [x, y, z] = chunk.map(u16::from);
        for d in [x | (y & 15) << 8, y >> 4 | z << 4] {
            if u32::from(d) < Q && n < 256 {
                out[n] = d;
                n += 1;
            }
        }
    }
    out
}
/// The centred binomial distribution from `PRF(seed, nonce)`.
fn noise(seed: &[u8], nonce: u8, eta: usize) -> Poly {
    let b = shake(256, &[seed, &[nonce]], 64 * eta);
    let bit = |i: usize| u16::from(b[i / 8] >> (i % 8) & 1);
    core::array::from_fn(|i| {
        let x = (0..eta).map(|j| bit(2 * i * eta + j)).sum();
        let y = (0..eta).map(|j| bit(2 * i * eta + eta + j)).sum();
        sub(x, y)
    })
}

/// The encapsulation key and the NTT secret vector of a seed.
fn expand(p: Params, d: &[u8]) -> (Vec<u8>, Vec<Poly>) {
    let g = sha3::<64>(&[d, &[p.k as u8]]);
    let (rho, sigma) = g.split_at(32);
    let sample = |nonce: usize| {
        let mut f = noise(sigma, nonce as u8, p.eta1);
        ntt(&mut f);
        f
    };
    let s: Vec<Poly> = (0..p.k).map(sample).collect();
    let mut public = Vec::with_capacity(p.public_len());
    for i in 0..p.k {
        let mut t = sample(p.k + i);
        for (j, sj) in s.iter().enumerate() {
            accumulate(&mut t, &sample_ntt(rho, j as u8, i as u8), sj);
        }
        encode(&mut public, &t, 12);
    }
    public.extend_from_slice(rho);
    (public, s)
}
pub(crate) fn public(p: Params, seed: &[u8]) -> Vec<u8> {
    expand(p, &seed[..32]).0
}
/// The expanded decapsulation key `dk_PKE || ek || H(ek) || z`.
pub(crate) fn expanded(p: Params, seed: &[u8]) -> Vec<u8> {
    let (public, s) = expand(p, &seed[..32]);
    let mut out = Vec::with_capacity(p.expanded_len());
    for f in &s {
        encode(&mut out, f, 12);
    }
    out.extend_from_slice(&public);
    out.extend_from_slice(&sha3::<32>(&[&public]));
    out.extend_from_slice(&seed[32..]);
    out
}
/// The length and modulus checks of an encapsulation key.
pub(crate) fn check_public(p: Params, public: &[u8]) -> bool {
    public.len() == p.public_len()
        && public[..384 * p.k].chunks_exact(384).all(|c| decode(c, 12).iter().all(|&x| u32::from(x) < Q))
}
fn encrypt(p: Params, public: &[u8], message: &[u8], coins: &[u8]) -> Vec<u8> {
    let (t, rho) = public.split_at(384 * p.k);
    let y: Vec<Poly> = (0..p.k)
        .map(|i| {
            let mut f = noise(coins, i as u8, p.eta1);
            ntt(&mut f);
            f
        })
        .collect();
    let mut out = Vec::with_capacity(p.ciphertext_len());
    for i in 0..p.k {
        let mut u = ZERO;
        for (j, yj) in y.iter().enumerate() {
            accumulate(&mut u, &sample_ntt(rho, i as u8, j as u8), yj);
        }
        inverse_ntt(&mut u);
        add_poly(&mut u, &noise(coins, (p.k + i) as u8, 2));
        encode(&mut out, &compress(&u, p.du), p.du);
    }
    let mut v = ZERO;
    for (tj, yj) in t.chunks_exact(384).zip(&y) {
        accumulate(&mut v, &decode(tj, 12), yj);
    }
    inverse_ntt(&mut v);
    add_poly(&mut v, &noise(coins, (2 * p.k) as u8, 2));
    add_poly(&mut v, &decompress(&decode(message, 1), 1));
    encode(&mut out, &compress(&v, p.dv), p.dv);
    out
}
/// Encapsulation with the randomness `m`: the shared secret and the ciphertext.
pub(crate) fn encapsulate(p: Params, public: &[u8], m: &[u8; 32]) -> (Vec<u8>, Vec<u8>) {
    let g = sha3::<64>(&[m, &sha3::<32>(&[public])]);
    let ciphertext = encrypt(p, public, m, &g[32..]);
    (g[..32].to_vec(), ciphertext)
}
/// The shared secret; a ciphertext that was not made for this key gives an unrelated one.
pub(crate) fn decapsulate(p: Params, seed: &[u8], ciphertext: &[u8]) -> Option<Vec<u8>> {
    if ciphertext.len() != p.ciphertext_len() {
        return None;
    }
    let (public, s) = expand(p, &seed[..32]);
    let (c1, c2) = ciphertext.split_at(32 * p.du * p.k);
    let mut product = ZERO;
    for (part, sj) in c1.chunks_exact(32 * p.du).zip(&s) {
        let mut u = decompress(&decode(part, p.du), p.du);
        ntt(&mut u);
        accumulate(&mut product, sj, &u);
    }
    inverse_ntt(&mut product);
    let v = decompress(&decode(c2, p.dv), p.dv);
    let w: Poly = core::array::from_fn(|i| sub(v[i], product[i]));
    let mut m = Vec::with_capacity(32);
    encode(&mut m, &compress(&w, 1), 1);
    let g = sha3::<64>(&[&m, &sha3::<32>(&[&public])]);
    let rejected = shake(256, &[&seed[32..], ciphertext], 32);
    let again = encrypt(p, &public, &m, &g[32..]);
    Some(implicit_rejection(again.into_iter().zip(ciphertext.iter().copied()), &g[..32], &rejected))
}

/// Always compare every ciphertext byte and read both secrets.
fn implicit_rejection(pairs: impl Iterator<Item = (u8, u8)>, accepted: &[u8], rejected: &[u8]) -> Vec<u8> {
    let differs = pairs.fold(0, |acc, (a, b)| acc | (a ^ b));
    let mask = std::hint::black_box((u16::from(differs).wrapping_sub(1) >> 8) as u8);
    accepted.iter().zip(rejected).map(|(k, r)| r ^ (mask & (r ^ k))).collect()
}

#[test]
fn implicit_rejection_scans_every_byte_for_each_parameter_set() {
    for p in [MLKEM512, MLKEM768, MLKEM1024] {
        let n = p.ciphertext_len();
        for mismatch in [0, n / 2, n - 1, n] {
            let mut visits = 0;
            let pairs = (0..n).map(|i| {
                assert_eq!(i, visits);
                visits += 1;
                (0, if mismatch == i { 0x80 } else { 0 })
            });
            let secret = implicit_rejection(pairs, &[0x5a; 32], &[0xa5; 32]);
            assert_eq!(visits, n);
            assert_eq!(secret, [if mismatch == n { 0x5a } else { 0xa5 }; 32]);
        }
        let seed = [0x13; 64];
        let (accepted, mut ct) = encapsulate(p, &public(p, &seed), &[5; 32]);
        assert_eq!(decapsulate(p, &seed, &ct), Some(accepted));
        for index in [0, n / 2, n - 1] {
            ct[index] ^= 1;
            let rejected = shake(256, &[&seed[32..], &ct], 32);
            assert_eq!(decapsulate(p, &seed, &ct), Some(rejected));
            ct[index] ^= 1;
        }
    }
}

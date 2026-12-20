//! FIPS 204 ML-DSA signature verification, for server certificates. Its inputs are all public.
//!
//! Adapted from Makepad's libs/web/crypto/src/mldsa.rs, which also makes keys and signs.
#![forbid(unsafe_code)]

use crate::ml_kem768::{shake256, Sponge};

const Q: i64 = 8380417;
/// The bits of `t` that a public key leaves out.
const D: u32 = 13;
type Poly = [i32; 256];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MlDsa { Ml44, Ml65, Ml87 }

struct Params {
    k: usize,
    l: usize,
    tau: usize,
    /// The largest coefficient the challenge times a secret can have.
    beta: i32,
    /// The length of the commitment hash in bytes.
    hash_len: usize,
    gamma1_bits: usize,
    gamma2: i32,
    omega: usize,
}

impl MlDsa {
    const fn params(self) -> Params {
        let (wide, narrow) = ((Q as i32 - 1) / 32, (Q as i32 - 1) / 88);
        match self {
            Self::Ml44 => Params { k: 4, l: 4, tau: 39, beta: 78, hash_len: 32, gamma1_bits: 18, gamma2: narrow, omega: 80 },
            Self::Ml65 => Params { k: 6, l: 5, tau: 49, beta: 196, hash_len: 48, gamma1_bits: 20, gamma2: wide, omega: 55 },
            Self::Ml87 => Params { k: 8, l: 7, tau: 60, beta: 120, hash_len: 64, gamma1_bits: 20, gamma2: wide, omega: 75 },
        }
    }

    pub const fn public_len(self) -> usize { 32 + 320 * self.params().k }

    pub const fn signature_len(self) -> usize {
        let p = self.params();
        p.hash_len + p.l * 32 * p.gamma1_bits + p.omega + p.k
    }

    /// Checks a pure ML-DSA signature with an empty context, the form X.509 and TLS use.
    pub fn verify(self, public: &[u8], message: &[u8], signature: &[u8]) -> bool {
        if public.len() != self.public_len() || signature.len() != self.signature_len() { return false; }
        let p = self.params();
        let (rho, t1) = public.split_at(32);
        let (challenge_hash, rest) = signature.split_at(p.hash_len);
        let (z, hints) = rest.split_at(p.l * 32 * p.gamma1_bits);
        let Some(hints) = unpack_hints(&p, hints) else { return false };
        let gamma1 = 1 << (p.gamma1_bits - 1);
        let mut z: Vec<Poly> = z.chunks_exact(32 * p.gamma1_bits)
            .map(|bytes| unpack(bytes, p.gamma1_bits).map(|v| gamma1 - v)).collect();
        if z.iter().flatten().any(|v| v.abs() >= gamma1 - p.beta) { return false; }
        z.iter_mut().for_each(ntt);
        let mut c = challenge(challenge_hash, p.tau);
        ntt(&mut c);

        let groups = (Q as i32 - 1) / (2 * p.gamma2);
        let high_bits = if groups == 16 { 4 } else { 6 };
        let mut commitment = Vec::with_capacity(p.k * 32 * high_bits);
        for ((row, t1), hint) in t1.chunks_exact(320).enumerate().zip(&hints) {
            // A z - c t1 2^d, in the transformed domain.
            let mut w = unpack(t1, 10).map(|v| v << D);
            ntt(&mut w);
            for (w, c) in w.iter_mut().zip(&c) { *w = mul(-*w, *c); }
            for (column, z) in z.iter().enumerate() {
                let a = matrix_entry(rho, row as u8, column as u8);
                for ((w, a), z) in w.iter_mut().zip(&a).zip(z) { *w = reduce(i64::from(*w) + i64::from(*a) * i64::from(*z)); }
            }
            inverse_ntt(&mut w);
            let high = std::array::from_fn(|i| {
                let (high, low) = decompose(w[i], p.gamma2);
                match hint[i] {
                    true if low > 0 => (high + 1) % groups,
                    true => (high + groups - 1) % groups,
                    false => high,
                }
            });
            pack(&mut commitment, &high, high_bits);
        }
        let key_hash = shake256::<64>(&[public]);
        let mu = shake256::<64>(&[&key_hash[..], &[0, 0], message]);
        shake256::<64>(&[&mu[..], &commitment])[..p.hash_len] == *challenge_hash
    }
}

/// `1753^(BitRev8(i))`.
const ZETAS: [i32; 256] = {
    let mut out = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut e = (i as u8).reverse_bits();
        let (mut base, mut v) = (1753i64, 1i64);
        while e > 0 {
            if e & 1 == 1 { v = v * base % Q; }
            base = base * base % Q;
            e >>= 1;
        }
        out[i] = v as i32;
        i += 1;
    }
    out
};

fn reduce(x: i64) -> i32 { x.rem_euclid(Q) as i32 }
fn mul(a: i32, b: i32) -> i32 { reduce(i64::from(a) * i64::from(b)) }

fn ntt(w: &mut Poly) {
    let (mut m, mut len) = (0, 128);
    while len >= 1 {
        for start in (0..256).step_by(2 * len) {
            m += 1;
            for j in start..start + len {
                let t = mul(ZETAS[m], w[j + len]);
                w[j + len] = reduce(i64::from(w[j] - t));
                w[j] = reduce(i64::from(w[j] + t));
            }
        }
        len /= 2;
    }
}

fn inverse_ntt(w: &mut Poly) {
    let (mut m, mut len) = (256, 1);
    while len < 256 {
        for start in (0..256).step_by(2 * len) {
            m -= 1;
            for j in start..start + len {
                let t = w[j];
                w[j] = reduce(i64::from(t + w[j + len]));
                w[j + len] = mul(-ZETAS[m], t - w[j + len]);
            }
        }
        len *= 2;
    }
    // 256^-1.
    for x in w { *x = mul(*x, 8347681); }
}

/// High and low parts of a residue with respect to `2 gamma2`.
fn decompose(r: i32, gamma2: i32) -> (i32, i32) {
    let mut low = r % (2 * gamma2);
    if low > gamma2 { low -= 2 * gamma2; }
    if r - low == Q as i32 - 1 { (0, low - 1) } else { ((r - low) / (2 * gamma2), low) }
}

/// Appends `bits` bits of each value, little-endian. 256 values always end on a whole byte.
fn pack(out: &mut Vec<u8>, values: &Poly, bits: usize) {
    let (mut acc, mut have) = (0u64, 0);
    for &value in values {
        acc |= (value as u64) << have;
        have += bits;
        while have >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            have -= 8;
        }
    }
}

fn unpack(bytes: &[u8], bits: usize) -> Poly {
    let mut bytes = bytes.iter();
    let (mut acc, mut have) = (0u64, 0);
    std::array::from_fn(|_| {
        while have < bits {
            acc |= u64::from(*bytes.next().unwrap()) << have;
            have += 8;
        }
        let value = acc & ((1 << bits) - 1);
        acc >>= bits;
        have -= bits;
        value as i32
    })
}

/// One entry of the public matrix `A`, which is stored transformed.
fn matrix_entry(rho: &[u8], row: u8, column: u8) -> Poly {
    let mut xof = Sponge::new(168, 0x1f, &[rho, &[column, row]]);
    let (mut out, mut n) = ([0; 256], 0);
    loop {
        for chunk in xof.block::<168>().chunks_exact(3) {
            let value = i32::from(chunk[0]) | i32::from(chunk[1]) << 8 | i32::from(chunk[2] & 0x7f) << 16;
            if i64::from(value) < Q {
                out[n] = value;
                n += 1;
                if n == 256 { return out; }
            }
        }
    }
}

/// The polynomial with `tau` coefficients of one or minus one that the hash stands for.
fn challenge(hash: &[u8], tau: usize) -> Poly {
    let mut xof = Sponge::new(136, 0x1f, &[hash]);
    let mut block = xof.block::<136>();
    let mut signs = u64::from_le_bytes(block[..8].try_into().unwrap());
    let (mut c, mut at) = ([0; 256], 8);
    for i in 256 - tau..256 {
        let j = loop {
            if at == block.len() { (block, at) = (xof.block(), 0); }
            at += 1;
            let j = usize::from(block[at - 1]);
            if j <= i { break j; }
        };
        c[i] = c[j];
        c[j] = if signs & 1 == 1 { -1 } else { 1 };
        signs >>= 1;
    }
    c
}

/// The hint bits of each row. Every hint has one encoding; any other is refused.
fn unpack_hints(p: &Params, packed: &[u8]) -> Option<Vec<[bool; 256]>> {
    let (indices, ends) = packed.split_at(p.omega);
    let mut at = 0;
    let mut out = vec![[false; 256]; p.k];
    for (hint, &end) in out.iter_mut().zip(ends) {
        let row = indices.get(at..usize::from(end))?;
        if row.windows(2).any(|pair| pair[0] >= pair[1]) { return None; }
        for &i in row { hint[usize::from(i)] = true; }
        at = usize::from(end);
    }
    indices[at..].iter().all(|&b| b == 0).then_some(out)
}

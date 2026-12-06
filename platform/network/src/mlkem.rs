//! ML-KEM-768 as specified in FIPS 203 (August 2024).
use crate::sha3::{sha3_256, Sha3_512, Shake128, Shake256, Zeroizing};

const Q: i16 = 3329;
const K: usize = 3;
const N: usize = 256;
const POLY_BYTES: usize = 384;
const PKE_KEY_BYTES: usize = K * POLY_BYTES;
type Poly = Zeroizing<i16, N>;

fn zero_poly() -> Poly {
    Zeroizing([0; N])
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
    let mut hash = Shake128::new();
    hash.update(rho);
    hash.update(&[col, row]);
    let mut reader = hash.into_reader();
    let mut poly = zero_poly();
    let mut n = 0;
    let mut block = [0; 168];
    loop {
        reader.read(&mut block);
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
    let mut prf = Shake256::new();
    prf.update(seed);
    prf.update(&[nonce]);
    let mut bytes = Zeroizing([0u8; 128]);
    prf.into_reader().read(&mut bytes[..]);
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

fn g(left: &[u8], right: &[u8]) -> Zeroizing<u8, 64> {
    let mut hash = Sha3_512::new();
    hash.update(left);
    hash.update(right);
    let mut seeds = Zeroizing([0; 64]);
    hash.finalise_into(&mut seeds);
    seeds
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

fn pke_decrypt(sk: &[u8], ct: &[u8]) -> Zeroizing<u8, 32> {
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
    let mut m = Zeroizing([0; 32]);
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

pub mod mlkem768 {
    use super::*;
    use std::fmt;

    pub const EK_LEN: usize = 1184;
    pub const DK_LEN: usize = 2400;
    pub const CT_LEN: usize = 1088;
    pub const SS_LEN: usize = 32;
    pub const KEYGEN_SEED_LEN: usize = 64;
    pub const ENCAPS_SEED_LEN: usize = 32;

    const H_OFFSET: usize = PKE_KEY_BYTES + EK_LEN;
    const Z_OFFSET: usize = H_OFFSET + 32;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Error {
        InvalidEncapsulationKey,
        InvalidDecapsulationKey,
        InvalidCiphertext,
        Rng,
    }

    #[derive(Clone, PartialEq, Eq)]
    pub struct EncapsulationKey([u8; EK_LEN]);

    impl EncapsulationKey {
        pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
            let bytes: &[u8; EK_LEN] = bytes.try_into().map_err(|_| Error::InvalidEncapsulationKey)?;
            if !valid_coefficients(&bytes[..PKE_KEY_BYTES]) {
                return Err(Error::InvalidEncapsulationKey);
            }
            Ok(Self(*bytes))
        }
        pub fn as_bytes(&self) -> &[u8; EK_LEN] {
            &self.0
        }
    }

    pub struct DecapsulationKey([u8; DK_LEN]);

    impl DecapsulationKey {
        pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
            let bytes: &[u8; DK_LEN] = bytes.try_into().map_err(|_| Error::InvalidDecapsulationKey)?;
            let ek = &bytes[PKE_KEY_BYTES..H_OFFSET];
            let valid = valid_coefficients(&bytes[..PKE_KEY_BYTES])
                & valid_coefficients(&ek[..PKE_KEY_BYTES])
                & (equal_mask(&sha3_256(ek), &bytes[H_OFFSET..Z_OFFSET]) == 0xff);
            if !valid {
                return Err(Error::InvalidDecapsulationKey);
            }
            Ok(Self(*bytes))
        }
        pub fn encapsulation_key(&self) -> EncapsulationKey {
            EncapsulationKey(self.0[PKE_KEY_BYTES..H_OFFSET].try_into().unwrap())
        }
        #[cfg(test)]
        pub fn to_bytes_for_test(&self) -> [u8; DK_LEN] {
            self.0
        }
    }

    #[derive(Clone, PartialEq, Eq)]
    pub struct Ciphertext([u8; CT_LEN]);

    impl Ciphertext {
        pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
            Ok(Self(bytes.try_into().map_err(|_| Error::InvalidCiphertext)?))
        }
        pub fn as_bytes(&self) -> &[u8; CT_LEN] {
            &self.0
        }
    }

    pub struct SharedSecret([u8; SS_LEN]);
    impl SharedSecret {
        pub fn as_bytes(&self) -> &[u8; SS_LEN] {
            &self.0
        }
    }

    macro_rules! secret {
        ($name:ident) => {
            impl fmt::Debug for $name {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(concat!(stringify!($name), "(REDACTED)"))
                }
            }
            impl Drop for $name {
                fn drop(&mut self) {
                    crate::sha3::wipe_words(&mut self.0);
                }
            }
        };
    }
    secret!(DecapsulationKey);
    secret!(SharedSecret);

    pub fn keygen() -> Result<(EncapsulationKey, DecapsulationKey), Error> {
        let mut seed = Zeroizing([0; KEYGEN_SEED_LEN]);
        crate::os_random(&mut seed[..]).map_err(|_| Error::Rng)?;
        Ok(keygen_from_seed(seed[..32].try_into().unwrap(), seed[32..].try_into().unwrap()))
    }

    /// Deterministic KeyGen_internal. Both seeds must be fresh, random and independent.
    pub fn keygen_from_seed(d: &[u8; 32], z: &[u8; 32]) -> (EncapsulationKey, DecapsulationKey) {
        let mut ek = EncapsulationKey([0; EK_LEN]);
        let mut dk = DecapsulationKey([0; DK_LEN]);
        pke_keygen(d, &mut ek.0, &mut dk.0[..PKE_KEY_BYTES]);
        dk.0[PKE_KEY_BYTES..H_OFFSET].copy_from_slice(&ek.0);
        dk.0[H_OFFSET..Z_OFFSET].copy_from_slice(&sha3_256(&ek.0));
        dk.0[Z_OFFSET..].copy_from_slice(z);
        (ek, dk)
    }

    pub fn encaps(ek: &EncapsulationKey) -> Result<(Ciphertext, SharedSecret), Error> {
        let mut m = Zeroizing([0; ENCAPS_SEED_LEN]);
        crate::os_random(&mut m[..]).map_err(|_| Error::Rng)?;
        Ok(encaps_from_seed(ek, &m))
    }

    /// Deterministic Encaps_internal. Use fresh uniform secret randomness for m.
    pub fn encaps_from_seed(ek: &EncapsulationKey, m: &[u8; 32]) -> (Ciphertext, SharedSecret) {
        let seeds = g(m, &sha3_256(&ek.0));
        let mut ct = Ciphertext([0; CT_LEN]);
        pke_encrypt(&ek.0, m, &seeds[32..], &mut ct.0);
        let mut ss = SharedSecret([0; SS_LEN]);
        ss.0.copy_from_slice(&seeds[..32]);
        (ct, ss)
    }

    pub fn decaps(dk: &DecapsulationKey, ct: &Ciphertext) -> SharedSecret {
        let m = pke_decrypt(&dk.0[..PKE_KEY_BYTES], &ct.0);
        let seeds = g(&m[..], &dk.0[H_OFFSET..Z_OFFSET]);
        let mut reject = Shake256::new();
        reject.update(&dk.0[Z_OFFSET..]);
        reject.update(&ct.0);
        let mut k_bar = Zeroizing([0; SS_LEN]);
        reject.into_reader().read(&mut k_bar[..]);
        let mut check = Zeroizing([0; CT_LEN]);
        pke_encrypt(&dk.0[PKE_KEY_BYTES..H_OFFSET], &m, &seeds[32..], &mut check[..]);
        let mask = equal_mask(&check[..], &ct.0);
        let mut ss = SharedSecret([0; SS_LEN]);
        for i in 0..SS_LEN {
            ss.0[i] = (seeds[i] & mask) | (k_bar[i] & !mask);
        }
        ss
    }
}

#[cfg(test)]
mod tests {
    use super::{mlkem768::*, *};
    use crate::{
        digest::sha256_hash,
        sha3::{shake256, Shake128, Shake256},
    };

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        assert_eq!(s.len(), N * 2);
        std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
    }

    #[test]
    fn compress_decompress_exact_all_q() {
        for d in [1, 4, 10] {
            for x in 0..Q as u16 {
                let exact = ((u32::from(x) << d) + 1664) / Q as u32;
                assert_eq!(compress(x, d), exact as u16 & ((1 << d) - 1), "x={x}, d={d}");
            }
            for y in 0..1 << d {
                let exact = (u32::from(y) * Q as u32 + (1 << (d - 1))) / (1 << d);
                assert_eq!(decompress(y, d), exact as u16, "y={y}, d={d}");
            }
        }
    }

    #[test]
    fn fips203_acvp_keygen_encaps_decaps_kats() {
        // Independent OpenSSL 3.5.5 vectors. Hashes cover every encoded byte.
        let vectors = [
            (
                std::array::from_fn(|i| i as u8),
                std::array::from_fn(|i| i as u8 + 32),
                std::array::from_fn(|i| i as u8 + 64),
                [
                    "0b7934c83125c788995e2ba6bd761e33046b3e40571be53e023309a29f398cc9",
                    "dac268bde6a8dd238e9887117d6b664e7a7a9350ad6b7c08a948e504809572a5",
                    "dbf4e9aa48b078ad46ec1c9c47bda8c2d2fec9d0e7a21bd48d2238a2abedb856",
                    "9cddd089ffe70e3996e76f7c8d06746df34d07e8657bc0fcf2bb0e1c3084aea1",
                    "dcfc80c6db46ff7028e3a4398651c063ae7a42c107a6dc8cb07141861698ab92",
                ],
            ),
            (
                hex("60fc548be08ae736c389cc9d1ba43f7b8b3739324604ee34adb7bf60c0c60817"),
                hex("6dc170237f3c8094c1b2c9b52d226d990d24579f01e43df3a50a74106f99376e"),
                hex("1227e9fdc9adafd6eb9d7794119a7eb3dbdbd2ea0e5ab357f587249dd27c22e5"),
                [
                    "b08863348ac7efaca7a38619f1d29cc72d1e3ce64aef457b9b09df761a87e916",
                    "50e23e6ade9f46812231ec2fc30d09ccd0c0a90667c0e5a90d730e8922cfa0b8",
                    "04d1d7af09b42ba351c19652d40a4c161a979dc3dbb4e87bea51f6a1e7740baf",
                    "9181cacb69928e5c86c8064d519ca066c9dd23f0f487d8f26a3e5fc121e46c03",
                    "2ca1523f9fd848cb5e8a10b71c45129114772f961b9dacac1f8a3802385a6824",
                ],
            ),
            (
                [0; 32],
                [255; 32],
                [0xa5; 32],
                [
                    "f95c185fe5b2335d2fc938dd889c6425944acd74376b6952bf1130f720f6ba99",
                    "f31d4f5bc13e531c4b6daa1821a6db52eddb1ba41b35a210cb72018b11339d6c",
                    "c9e8e52d49d05b660cdc18811d8b747b266d44f040aa96226b639bd8f34e57d9",
                    "728c07e8781b92674301911f1cabdc265eda542a4b390999bdf620f1ad90ed16",
                    "c2b23ca23086155b3f13ccd4a72745f60ca8599ef070c237393c07e85d9ee7b9",
                ],
            ),
        ];
        fn flip0(ct: &Ciphertext) -> Ciphertext {
            let mut bytes = *ct.as_bytes();
            bytes[0] ^= 1;
            Ciphertext::from_bytes(&bytes).unwrap()
        }
        for (index, (d, z, m, v)) in vectors.into_iter().enumerate() {
            let (ek, dk) = keygen_from_seed(&d, &z);
            let (ct, ss) = encaps_from_seed(&ek, &m);
            if index == 0 {
                assert_eq!(&ek.as_bytes()[..16], &hex::<16>("298aa10d423c8dda069d02bc59e6cdf0"));
                assert_eq!(&dk.to_bytes_for_test()[..16], &hex::<16>("27d2a77f33756f61208ef113abe82595"));
                assert_eq!(&ct.as_bytes()[..16], &hex::<16>("695a60d9c79f08343ed9ff5802582063"));
            }
            assert_eq!(sha256_hash(ek.as_bytes()), hex(v[0]), "ek {index}");
            assert_eq!(sha256_hash(&dk.to_bytes_for_test()), hex(v[1]), "dk {index}");
            assert_eq!(sha256_hash(ct.as_bytes()), hex(v[2]), "ct {index}");
            assert_eq!(ss.as_bytes(), &hex(v[3]), "encaps {index}");
            assert_eq!(decaps(&dk, &ct).as_bytes(), &hex(v[3]), "decaps {index}");
            assert_eq!(decaps(&dk, &flip0(&ct)).as_bytes(), &hex(v[4]), "reject {index}");
        }

        let mut seeds = Shake128::new().into_reader();
        let mut transcript = Shake256::new();
        for _ in 0..100 {
            let (mut d, mut z, mut m) = ([0; 32], [0; 32], [0; 32]);
            seeds.read(&mut d);
            seeds.read(&mut z);
            seeds.read(&mut m);
            let (ek, dk) = keygen_from_seed(&d, &z);
            let (ct, ss) = encaps_from_seed(&ek, &m);
            assert_eq!(decaps(&dk, &ct).as_bytes(), ss.as_bytes());
            transcript.update(ek.as_bytes());
            transcript.update(&dk.to_bytes_for_test());
            transcript.update(ct.as_bytes());
            transcript.update(ss.as_bytes());
            transcript.update(decaps(&dk, &flip0(&ct)).as_bytes());
        }
        let mut result = [0; 32];
        transcript.into_reader().read(&mut result);
        assert_eq!(result, hex("688895da286b7252f81188a9e49db5ab5cdcb153c4cfb57ea9e758fd08af810d"));
    }

    fn set_coeff(bytes: &mut [u8], index: usize, value: u16) {
        let offset = index * 12 / 8;
        let shift = index * 12 % 8;
        let pair = u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap());
        bytes[offset..offset + 2]
            .copy_from_slice(&((pair & !(0xfff << shift)) | value << shift).to_le_bytes());
    }

    #[test]
    fn encapsulation_key_modulus_check() {
        let (ek, _) = keygen_from_seed(&[1; 32], &[2; 32]);
        assert!(EncapsulationKey::from_bytes(ek.as_bytes()).unwrap() == ek);
        for index in [0, 384, 767] {
            for value in [3329, 4095] {
                let mut bytes = *ek.as_bytes();
                set_coeff(&mut bytes, index, value);
                assert_eq!(EncapsulationKey::from_bytes(&bytes).err(), Some(Error::InvalidEncapsulationKey));
            }
        }
        for len in [EK_LEN - 1, EK_LEN + 1] {
            assert_eq!(
                EncapsulationKey::from_bytes(&vec![0; len]).err(),
                Some(Error::InvalidEncapsulationKey)
            );
        }
    }

    #[test]
    fn decapsulation_key_validation() {
        let (ek, dk) = keygen_from_seed(&[3; 32], &[4; 32]);
        let original = dk.to_bytes_for_test();
        assert!(DecapsulationKey::from_bytes(&original).unwrap().encapsulation_key() == ek);
        for start in [0, PKE_KEY_BYTES] {
            let mut bytes = original;
            set_coeff(&mut bytes[start..], 767, 3329);
            // Isolate the embedded key's modulus check from its hash check.
            let h = sha3_256(&bytes[PKE_KEY_BYTES..2336]);
            bytes[2336..2368].copy_from_slice(&h);
            assert_eq!(DecapsulationKey::from_bytes(&bytes).err(), Some(Error::InvalidDecapsulationKey));
        }
        let mut bytes = original;
        bytes[2336] ^= 1;
        assert_eq!(DecapsulationKey::from_bytes(&bytes).err(), Some(Error::InvalidDecapsulationKey));
        for len in [DK_LEN - 1, DK_LEN + 1] {
            assert_eq!(
                DecapsulationKey::from_bytes(&vec![0; len]).err(),
                Some(Error::InvalidDecapsulationKey)
            );
        }
    }

    #[test]
    fn decaps_implicit_rejection() {
        let z = [9; 32];
        let (ek, dk) = keygen_from_seed(&[8; 32], &z);
        let (ct, ss) = encaps_from_seed(&ek, &[7; 32]);
        for i in [0, 544, 1087] {
            for bit in 0..8 {
                let mut bytes = *ct.as_bytes();
                bytes[i] ^= 1 << bit;
                let mut expected = [0; 32];
                shake256(&[z.as_slice(), &bytes].concat(), &mut expected);
                let actual = decaps(&dk, &Ciphertext::from_bytes(&bytes).unwrap());
                assert_eq!(actual.as_bytes(), &expected);
                assert_ne!(actual.as_bytes(), ss.as_bytes());
            }
        }
        for len in [CT_LEN - 1, CT_LEN + 1] {
            assert_eq!(Ciphertext::from_bytes(&vec![0; len]).err(), Some(Error::InvalidCiphertext));
        }
    }

    #[test]
    fn random_roundtrip_100() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..100 {
            let (ek, dk) = keygen().unwrap();
            assert!(seen.insert(sha256_hash(ek.as_bytes())), "repeated random key");
            let (ct, ss) = encaps(&ek).unwrap();
            assert_eq!(decaps(&dk, &ct).as_bytes(), ss.as_bytes());
        }
    }
}

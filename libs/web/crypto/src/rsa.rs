//! RFC 8017. Secret operands use a public limb width throughout Montgomery arithmetic.
//! Blind the input modulo the public modulus before splitting into its CRT residues.
use crate::{
    ct_eq, digest, random, HashAlg, KeyMaterial, Result, RngFn, SecretBytes, SignParams, SubtleEngine, ACCESS, DATA, OP,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RsaAlgKind {
    Oaep,
    Pss,
    Pkcs1,
}

pub const MAX_RSA_BITS: usize = 16_384;
type Words = Vec<u64>;

fn read(bytes: &[u8]) -> Result<Words> {
    read_width(bytes, bytes.len().div_ceil(8).max(1))
}
/// Pad CRT exponents and coefficients to their prime's width before use.
fn read_width(bytes: &[u8], k: usize) -> Result<Words> {
    if k == 0 || k > MAX_RSA_BITS / 64 || bytes.len() > k * 8 {
        return Err(DATA);
    }
    let mut w = vec![0; k];
    for (i, &b) in bytes.iter().rev().enumerate() {
        w[i / 8] |= u64::from(b) << (8 * (i % 8))
    }
    Ok(w)
}
fn write(w: &[u64], n: usize) -> Vec<u8> {
    (0..n).rev().map(|i| (w[i / 8] >> (8 * (i % 8))) as u8).collect()
}
fn minimal(bytes: &[u8]) -> &[u8] {
    &bytes[bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len())..]
}
fn bits(w: &[u64]) -> usize {
    w.iter().rposition(|&v| v != 0).map_or(0, |i| 64 * (i + 1) - w[i].leading_zeros() as usize)
}
fn small(n: u64, k: usize) -> Words {
    let mut w = vec![0; k];
    w[0] = n;
    w
}
fn add(a: &[u64], b: &[u64], k: usize) -> (Words, u64) {
    let mut w = vec![0; k];
    let mut c = 0u128;
    for i in 0..k {
        c += u128::from(a[i]) + u128::from(b[i]);
        w[i] = c as u64;
        c >>= 64
    }
    (w, c as u64)
}
fn sub(a: &[u64], b: &[u64], k: usize) -> (Words, u64) {
    let mut w = vec![0; k];
    let borrow = subtract_into(&mut w, a, b);
    (w, borrow)
}
fn subtract_into(w: &mut [u64], a: &[u64], b: &[u64]) -> u64 {
    let mut c = false;
    for i in 0..w.len() {
        let (d, b1) = a[i].overflowing_sub(b[i]);
        let (d, b2) = d.overflowing_sub(c as u64);
        w[i] = d;
        c = b1 | b2;
    }
    c as u64
}
fn select(a: &[u64], b: &[u64], bit: u64, k: usize) -> Words {
    let mask = 0u64.wrapping_sub(std::hint::black_box(bit));
    let mut w = vec![0; k];
    for i in 0..k {
        w[i] = b[i] ^ ((a[i] ^ b[i]) & mask)
    }
    w
}
fn is_zero(w: &[u64]) -> bool {
    w.iter().fold(0, |x, v| x | v) == 0
}
fn equal(a: &[u64], b: &[u64], k: usize) -> bool {
    a[..k].iter().zip(&b[..k]).fold(0, |v, (a, b)| v | (a ^ b)) == 0
}
fn reduce(w: &[u64], carry: u64, n: &[u64], k: usize) -> (Words, u64) {
    let (d, borrow) = sub(w, n, k);
    let take = carry | (1 - borrow);
    (select(&d, w, take, k), take)
}
fn sub_mod(a: &[u64], b: &[u64], n: &[u64], k: usize) -> Words {
    let (d, borrow) = sub(a, b, k);
    select(&add(&d, n, k).0, &d, borrow, k)
}
/// Shift in a bit, then conditionally subtract n. Scratch is reused for every bit.
fn shift_reduce(r: &mut [u64], n: &[u64], diff: &mut [u64], mut bit: u64) -> u64 {
    for word in r.iter_mut() {
        let next = *word >> 63;
        *word = (*word << 1) | bit;
        bit = next;
    }
    let take = bit | (1 - subtract_into(diff, r, n));
    let mask = 0u64.wrapping_sub(std::hint::black_box(take));
    for (x, &d) in r.iter_mut().zip(diff.iter()) {
        *x ^= (*x ^ d) & mask;
    }
    take
}
/// Binary long division, including the leading zero limbs of the dividend.
fn divide(a: &[u64], abits: usize, n: &[u64], k: usize) -> (Words, Words) {
    let mut q = vec![0; abits.div_ceil(64)];
    let mut r = vec![0; k];
    let mut diff = vec![0; k];
    for i in (0..abits).rev() {
        let take = shift_reduce(&mut r, n, &mut diff, (a[i / 64] >> (i % 64)) & 1);
        q[i / 64] |= take << (i % 64);
    }
    (q, r)
}
fn wide_mul(a: &[u64], ka: usize, b: &[u64], kb: usize) -> Words {
    let mut t = vec![0; ka + kb];
    for i in 0..ka {
        let mut c = 0u128;
        for j in 0..kb {
            c += u128::from(a[i]) * u128::from(b[j]) + u128::from(t[i + j]);
            t[i + j] = c as u64;
            c >>= 64
        }
        t[i + kb] = c as u64;
    }
    t
}
fn product(a: &[u64], ka: usize, b: &[u64], kb: usize, width: usize) -> Result<Words> {
    let mut t = wide_mul(a, ka, b, kb);
    if t.iter().skip(width).fold(0, |acc, v| acc | v) != 0 {
        return Err(DATA);
    }
    t.resize(width, 0);
    Ok(t)
}
struct Field {
    modulus: Words,
    k: usize,
    factor: u64,
    rr: Words,
    one: Words,
}
impl Field {
    fn new(n: Words, k: usize) -> Self {
        let mut inv = 1u64;
        for _ in 0..6 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(n[0].wrapping_mul(inv)))
        }
        let mut one = small(1, k);
        let mut diff = vec![0; k];
        for _ in 0..64 * k {
            shift_reduce(&mut one, &n, &mut diff, 0);
        }
        // Starting from R, reach R * 2^k by doubling, then R * 2^(64k) by six
        // Montgomery squarings. This also works for a partially filled top limb.
        let mut field = Self { modulus: n, k, factor: inv.wrapping_neg(), rr: one.clone(), one };
        for _ in 0..k {
            shift_reduce(&mut field.rr, &field.modulus, &mut diff, 0);
        }
        for _ in 0..6 {
            field.rr = field.mul(&field.rr, &field.rr);
        }
        field
    }
    fn mul(&self, a: &[u64], b: &[u64]) -> Words {
        let k = self.k;
        let mut t = wide_mul(a, k, b, k);
        let mut high = 0u128;
        for i in 0..k {
            let m = t[i].wrapping_mul(self.factor);
            let mut c = 0u128;
            for j in 0..k {
                c += u128::from(m) * u128::from(self.modulus[j]) + u128::from(t[i + j]);
                t[i + j] = c as u64;
                c >>= 64;
            }
            // The previous row's overflow belongs at i+k. No earlier limb
            // depends on it, so carry it here instead of traversing the tail.
            c += u128::from(t[i + k]) + high;
            t[i + k] = c as u64;
            high = c >> 64;
        }
        reduce(&t[k..], high as u64, &self.modulus, k).0
    }
    fn mont(&self, w: &[u64]) -> Words {
        self.mul(w, &self.rr)
    }
    fn normal(&self, w: &[u64]) -> Words {
        self.mul(w, &small(1, self.k))
    }
    fn pow(&self, base: &[u64], exp: &[u64], nbits: usize) -> Words {
        // Four-bit fixed windows. Scan every power on every lookup so neither
        // the memory addresses nor the multiply schedule depend on the digit.
        let mut powers = Vec::with_capacity(16);
        powers.push(self.one.clone());
        powers.push(base.to_vec());
        for i in 2..16 {
            powers.push(self.mul(&powers[i - 1], base));
        }
        let mut acc = self.one.clone();
        for i in (0..nbits).step_by(4).rev() {
            let width = (nbits - i).min(4);
            for _ in 0..width {
                acc = self.mul(&acc, &acc);
            }
            let digit = (exp[i / 64] >> (i % 64)) & ((1 << width) - 1);
            let mut factor = vec![0; self.k];
            for (j, power) in powers.iter().enumerate() {
                let mask = 0u64.wrapping_sub(std::hint::black_box((digit == j as u64) as u64));
                for limb in 0..self.k {
                    factor[limb] |= power[limb] & mask;
                }
            }
            acc = self.mul(&acc, &factor);
        }
        acc
    }
    fn sample(&self, nbits: usize, rng: RngFn) -> Result<Words> {
        let mut buf = vec![0; nbits.div_ceil(8)];
        loop {
            random(rng, &mut buf)?;
            buf[0] &= 0xff >> ((8 - nbits % 8) % 8);
            let r = read_width(&buf, self.k)?;
            if (sub(&r, &self.modulus, self.k).1 == 1) & !is_zero(&r) {
                return Ok(r);
            }
        }
    }
}
fn half(mut x: Words, mut carry: u64, k: usize) -> Words {
    for w in x[..k].iter_mut().rev() {
        let v = *w;
        *w = (v >> 1) | (carry << 63);
        carry = v & 1;
    }
    x
}
/// Division by two in the odd ring Z/eZ, keeping the carry above its top limb.
fn half_mod(a: &[u64], e: &[u64], k: usize) -> Words {
    let (sum, c) = add(a, e, k);
    let odd = a[0] & 1;
    half(select(&sum, a, odd, k), c & odd, k)
}
/// Find d with ed = 1 mod phi. Invert phi modulo the public odd exponent first.
/// Each active binary-GCD step halves one operand, decreasing the sum of their
/// bit lengths. The loop bound depends only on e. The coefficient of the surviving
/// gcd is the inverse, and (1 + phi * (-inverse mod e)) / e is an exact division.
fn private_exponent(phi: &[u64], k: usize, e: &[u64]) -> Option<Words> {
    let ebits = bits(e);
    let ek = ebits.div_ceil(64);
    let mut u = divide(phi, k * 64, e, ek).1;
    let mut v = e.to_vec();
    let one = small(1, ek);
    let (mut x, mut y) = (one.clone(), vec![0; ek]);
    for _ in 0..2 * ebits {
        let (diff, borrow) = sub(&u, &v, ek);
        let both_odd = u[0] & v[0] & 1;
        let reduce_u = both_odd & (1 - borrow);
        let reduce_v = both_odd & borrow;
        let halve_u = (1 - (u[0] & 1)) | reduce_u;
        let next_u = half(select(&diff, &u, reduce_u, ek), 0, ek);
        let next_v = half(select(&sub(&v, &u, ek).0, &v, reduce_v, ek), 0, ek);
        let next_x = half_mod(&select(&sub_mod(&x, &y, e, ek), &x, reduce_u, ek), e, ek);
        let next_y = half_mod(&select(&sub_mod(&y, &x, e, ek), &y, reduce_v, ek), e, ek);
        u = select(&next_u, &u, halve_u, ek);
        x = select(&next_x, &x, halve_u, ek);
        v = select(&v, &next_v, halve_u, ek);
        y = select(&y, &next_y, halve_u, ek);
    }
    let u_is_one = equal(&u, &one, ek);
    if !(u_is_one | equal(&v, &one, ek)) {
        return None;
    }
    let inverse = select(&x, &y, u_is_one as u64, ek);
    let mut numerator = wide_mul(phi, k, &sub(e, &inverse, ek).0, ek);
    let mut carry = true;
    for w in &mut numerator[..k + ek] {
        (*w, carry) = w.overflowing_add(carry as u64)
    }
    Some(divide(&numerator, (k + ek) * 64, e, ek).0)
}
fn prime(nbits: usize, e: &[u64], rng: RngFn, engine: &SubtleEngine) -> Result<Words> {
    let k = nbits.div_ceil(64);
    let mut buf = vec![0; nbits.div_ceil(8)];
    let remainder = |words: &[u64], p: u64| {
        words.iter().rev().fold(0u128, |r, &v| ((r << 64) | u128::from(v)) % u128::from(p))
    };
    let exponent = &e[..bits(e).div_ceil(64)];
    let sieve = [
        3u64, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97, 101, 103,
        107, 109, 113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181, 191, 193, 197, 199, 211, 223,
        227, 229, 233, 239, 241, 251,
    ].map(|p| (p, remainder(exponent, p) == 0));
    'candidate: loop {
        engine.check_active()?;
        random(rng, &mut buf)?;
        let mut n = read(&buf)?;
        let top = (nbits - 1) % 64;
        n[k - 1] &= u64::MAX >> (63 - top);
        for i in [nbits - 1, nbits - 2, 0] {
            n[i / 64] |= 1 << (i % 64)
        }
        // A shared factor of n-1 and e would force both primes to be discarded
        // at inversion, even if this candidate passed every primality round.
        for &(p, divides_e) in &sieve {
            let rem = remainder(&n[..k], p);
            if rem == 0 || (divides_e && rem == 1) {
                continue 'candidate;
            }
        }
        let one = small(1, k);
        let minus_one = sub(&n, &one, k).0;
        let field = Field::new(n, k);
        let neg = field.mont(&minus_one);
        let mut d = minus_one.clone();
        let mut s = 0;
        while d[0] & 1 == 0 {
            let mut hi = 0;
            for w in d[..k].iter_mut().rev() {
                let v = *w;
                *w = (v >> 1) | hi;
                hi = v << 63
            }
            s += 1;
        }
        for _ in 0..64 {
            engine.check_active()?;
            let mut a = field.sample(nbits, rng)?;
            while equal(&a, &one, k) || equal(&a, &minus_one, k) {
                a = field.sample(nbits, rng)?
            }
            let mut x = field.pow(&field.mont(&a), &d, nbits - s);
            if equal(&x, &field.one, k) || equal(&x, &neg, k) {
                continue;
            }
            let mut pass = false;
            for _ in 1..s {
                x = field.mul(&x, &x);
                if equal(&x, &neg, k) {
                    pass = true;
                    break;
                }
            }
            if !pass {
                continue 'candidate;
            }
        }
        return Ok(field.modulus);
    }
}
pub(crate) fn check_parameters(length: u16, exponent: &[u8]) -> Result<()> {
    let length = usize::from(length);
    let e = read(minimal(exponent)).map_err(|_| OP)?;
    if !(1024..=MAX_RSA_BITS).contains(&length) || bits(&e) < 2 || bits(&e) >= length || e[0] & 1 == 0 {
        return Err(OP);
    }
    Ok(())
}
pub(crate) fn generate(
    length: u16,
    exponent: &[u8],
    rng: RngFn,
    engine: &SubtleEngine,
) -> Result<(KeyMaterial, KeyMaterial)> {
    check_parameters(length, exponent)?;
    let length = usize::from(length);
    let e = minimal(exponent);
    let ew = read(e)?;
    let lp = length.div_ceil(2);
    let lq = length / 2;
    loop {
        let p = prime(lp, &ew, rng, engine)?;
        let q = prime(lq, &ew, rng, engine)?;
        if let Some(pair) = from_primes((p, lp), (q, lq), e)? {
            return Ok(pair);
        }
    }
}
fn from_primes(
    (p, lp): (Words, usize), (q, lq): (Words, usize), e: &[u8],
) -> Result<Option<(KeyMaterial, KeyMaterial)>> {
    let length = lp + lq;
    let (kp, kq, k) = (p.len(), q.len(), length.div_ceil(64));
    if kp == kq && equal(&p, &q, kp) {
        return Ok(None);
    }
    let pm = sub(&p, &small(1, kp), kp).0;
    let qm = sub(&q, &small(1, kq), kq).0;
    let phi = product(&pm, kp, &qm, kq, k)?;
    let Some(d) = private_exponent(&phi, k, &read(e)?) else { return Ok(None) };
    let n = write(&product(&p, kp, &q, kq, k)?, length.div_ceil(8));
    let fp = Field::new(p, kp);
    let qi = fp.normal(&fp.pow(&fp.mont(&divide(&q, lq, &fp.modulus, kp).1), &sub(&pm, &small(1, kp), kp).0, lp));
    let secret = |w: &[u64], width: usize| SecretBytes::new(write(w, width.div_ceil(8)));
    let private = KeyMaterial::RsaPrivate {
        n: n.clone(),
        e: e.to_vec(),
        d: secret(&d, length),
        p: secret(&fp.modulus, lp),
        q: secret(&q, lq),
        dp: secret(&divide(&d, length, &pm, kp).1, lp),
        dq: secret(&divide(&d, length, &qm, kq).1, lq),
        qi: secret(&qi, lp),
    };
    Ok(Some((KeyMaterial::RsaPublic { n, e: e.to_vec() }, private)))
}
pub(crate) fn public_bits(n: &[u8], e: &[u8]) -> Result<usize> {
    let n = read(n)?;
    let e = read_width(e, n.len())?;
    let size = bits(&n);
    if !(1024..=MAX_RSA_BITS).contains(&size) || n[0] & 1 == 0 || e[0] & 1 == 0 || bits(&e) < 2 || sub(&e, &n, n.len()).1 == 0 {
        return Err(DATA);
    }
    Ok(size)
}
pub(crate) fn validate_private(key: &KeyMaterial) -> Result<()> {
    let KeyMaterial::RsaPrivate { n, e, d, p, q, dp, dq, qi } = key else { return Err(DATA) };
    let size = public_bits(n, e)?;
    let k = size.div_ceil(64);
    let (p, q) = (read(&p.0)?, read(&q.0)?);
    let (kp, kq) = (bits(&p).div_ceil(64), bits(&q).div_ceil(64));
    if bits(&p) < 2 || bits(&q) < 2 || p[0] & q[0] & 1 == 0 || (kp == kq && equal(&p, &q, kp))
        || product(&p, kp, &q, kq, k)? != read(n)?
    {
        return Err(DATA);
    }
    let d = read_width(&d.0, k)?;
    let e = read(e)?;
    if sub(&d, &read(n)?, k).1 == 0 {
        return Err(DATA);
    }
    for (prime, width, expected) in [(&p, kp, dp), (&q, kq, dq)] {
        let one = small(1, width);
        let m = sub(prime, &one, width).0;
        let r = divide(&d, k * 64, &m, width).1;
        if r != read_width(&expected.0, width)? {
            return Err(DATA);
        }
        let mut v = vec![0; width];
        for i in (0..bits(&e)).rev() {
            let (a, c) = add(&v, &v, width);
            v = reduce(&a, c, &m, width).0;
            if e[i / 64] >> (i % 64) & 1 != 0 {
                let (a, c) = add(&v, &r, width);
                v = reduce(&a, c, &m, width).0
            }
        }
        if v != one {
            return Err(DATA);
        }
    }
    let fp = Field::new(p.clone(), kp);
    let qi = read_width(&qi.0, kp)?;
    if sub(&qi, &p, kp).1 == 0 || fp.mul(&fp.mont(&divide(&q, kq * 64, &p, kp).1), &qi) != small(1, kp) {
        return Err(DATA);
    }
    Ok(())
}
fn modulus(key: &KeyMaterial) -> Result<(&[u8], &[u8])> {
    match key {
        KeyMaterial::RsaPublic { n, e } | KeyMaterial::RsaPrivate { n, e, .. } => Ok((n, e)),
        _ => Err(ACCESS),
    }
}
fn transform(key: &KeyMaterial, input: &[u8], private: Option<RngFn>) -> Result<Vec<u8>> {
    let (n, e) = modulus(key)?;
    let nbits = public_bits(n, e)?;
    let width = n.len();
    let k = width.div_ceil(8);
    let (n, e) = (read(n)?, read(e)?);
    let c = read(input)?;
    if input.len() != width || sub(&c, &n, k).1 == 0 {
        return Err(OP);
    }
    let modulus = Field::new(n, k);
    let ebits = bits(&e);
    // Only the public exponent selects multiplies here. It is usually sparse.
    let public = |v: &[u64]| {
        let base = modulus.mont(v);
        let mut acc = modulus.one.clone();
        for i in (0..ebits).rev() {
            acc = modulus.mul(&acc, &acc);
            if (e[i / 64] >> (i % 64)) & 1 != 0 {
                acc = modulus.mul(&acc, &base);
            }
        }
        modulus.normal(&acc)
    };
    let Some(rng) = private else { return Ok(write(&public(&c), width)) };
    let KeyMaterial::RsaPrivate { p, q, dp, dq, qi, .. } = key else { return Err(ACCESS) };
    let prime_field = |v: &SecretBytes| -> Result<Field> {
        let n = read(v.as_bytes())?;
        if n.len() > k || n[0] & 1 == 0 || equal(&n, &small(1, n.len()), n.len()) {
            return Err(DATA);
        }
        let width = n.len();
        Ok(Field::new(n, width))
    };
    let (fp, fq) = (prime_field(p)?, prime_field(q)?);
    let residue = |v: &[u64], f: &Field| divide(v, k * 64, &f.modulus, f.k).1;
    let (r, rp, rq) = loop {
        let r = modulus.sample(nbits, rng)?;
        let rp = residue(&r, &fp);
        let rq = residue(&r, &fq);
        if !(is_zero(&rp) | is_zero(&rq)) {
            break (r, rp, rq);
        }
    };
    let blinded = modulus.mul(&modulus.mont(&public(&r)), &c);
    let unblind = |f: &Field, d: &SecretBytes, blind_factor: &[u64]| -> Result<Words> {
        let m = f.pow(&f.mont(&residue(&blinded, f)), &read_width(&d.0, f.k)?, f.k * 64);
        let inverse = f.pow(&f.mont(blind_factor), &sub(&f.modulus, &small(2, f.k), f.k).0, f.k * 64);
        Ok(f.normal(&f.mul(&m, &inverse)))
    };
    let mp = unblind(&fp, dp, &rp)?;
    let mut mq = unblind(&fq, dq, &rq)?;
    let delta = sub_mod(&mp, &divide(&mq, fq.k * 64, &fp.modulus, fp.k).1, &fp.modulus, fp.k);
    let h = fp.mul(&fp.mont(&delta), &read_width(&qi.0, fp.k)?);
    mq.resize(k, 0);
    let m = add(&product(&h, fp.k, &fq.modulus, fq.k, k)?, &mq, k).0;
    if !equal(&public(&m), &c, k) {
        return Err(OP);
    }
    Ok(write(&m, width))
}
fn mgf(hash: HashAlg, seed: &[u8], out: &mut [u8]) {
    let mut input = seed.to_vec();
    input.extend_from_slice(&[0; 4]);
    for (i, chunk) in out.chunks_mut(hash.bytes()).enumerate() {
        input[seed.len()..].copy_from_slice(&(i as u32).to_be_bytes());
        for (byte, mask) in chunk.iter_mut().zip(digest(hash, &input)) {
            *byte ^= mask
        }
    }
}
pub(crate) fn oaep(
    key: &KeyMaterial,
    hash: HashAlg,
    label: &[u8],
    data: &[u8],
    rng: RngFn,
    encrypt: bool,
) -> Result<Vec<u8>> {
    let k = modulus(key)?.0.len();
    let h = hash.bytes();
    let max = k.checked_sub(2 * h + 2).ok_or(OP)?;
    let lhash = digest(hash, label);
    if encrypt {
        if data.len() > max {
            return Err(OP);
        }
        let mut em = vec![0; k];
        let (seed, db) = em[1..].split_at_mut(h);
        random(rng, seed)?;
        db[..h].copy_from_slice(&lhash);
        let offset = db.len() - data.len();
        db[offset - 1] = 1;
        db[offset..].copy_from_slice(data);
        mgf(hash, seed, db);
        mgf(hash, db, seed);
        transform(key, &em, None)
    } else {
        let mut em = transform(key, data, Some(rng))?;
        let mut bad = em[0];
        let (seed, db) = em[1..].split_at_mut(h);
        mgf(hash, db, seed);
        mgf(hash, seed, db);
        bad |= (!ct_eq(&db[..h], &lhash)) as u8;
        let mut waiting = 1;
        let mut start = 0;
        for (i, &v) in db.iter().enumerate().skip(h) {
            let one = (v == 1) as u8;
            bad |= waiting & (v != 0) as u8 & (1 - one);
            let mask = 0usize.wrapping_sub((waiting & one) as usize);
            start = (start & !mask) | ((i + 1) & mask);
            waiting &= 1 - one;
        }
        if bad | waiting != 0 {
            return Err(OP);
        }
        Ok(db[start..].to_vec())
    }
}
fn pkcs1(hash: HashAlg, data: &[u8], k: usize) -> Result<Vec<u8>> {
    let prefix: &[u8] = match hash {
        HashAlg::Sha1 => &[0x30, 0x21, 0x30, 9, 6, 5, 0x2b, 0x0e, 3, 2, 0x1a, 5, 0, 4, 20],
        HashAlg::Sha256 => &[0x30, 0x31, 0x30, 13, 6, 9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2, 1, 5, 0, 4, 32],
        HashAlg::Sha384 => &[0x30, 0x41, 0x30, 13, 6, 9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2, 2, 5, 0, 4, 48],
        HashAlg::Sha512 => &[0x30, 0x51, 0x30, 13, 6, 9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2, 3, 5, 0, 4, 64],
    };
    let pad = k.checked_sub(3 + prefix.len() + hash.bytes()).filter(|p| *p >= 8).ok_or(OP)?;
    let mut em = vec![0, 1];
    em.resize(2 + pad, 255);
    em.push(0);
    em.extend_from_slice(prefix);
    em.extend(digest(hash, data));
    Ok(em)
}
fn pss_hash(hash: HashAlg, data: &[u8], salt: &[u8]) -> Vec<u8> {
    let mut m = vec![0; 8];
    m.extend(digest(hash, data));
    m.extend_from_slice(salt);
    digest(hash, &m)
}
pub(crate) fn sign(
    key: &KeyMaterial,
    kind: RsaAlgKind,
    h: HashAlg,
    p: &SignParams,
    data: &[u8],
    rng: RngFn,
) -> Result<Vec<u8>> {
    let (n, _) = modulus(key)?;
    let k = n.len();
    let em = match (kind, p) {
        (RsaAlgKind::Pkcs1, SignParams::Pkcs1) => pkcs1(h, data, k)?,
        (RsaAlgKind::Pss, SignParams::Pss { salt_length }) => {
            let nbits = bits(&read(n)?).checked_sub(1).ok_or(OP)?;
            let len = nbits.div_ceil(8);
            let db_len = len.checked_sub(h.bytes() + 1).ok_or(OP)?;
            if *salt_length >= db_len {
                return Err(OP);
            }
            let mut em = vec![0; k];
            let db = &mut em[k - len..k - len + db_len];
            let pos = db.len() - salt_length - 1;
            db[pos] = 1;
            random(rng, &mut db[pos + 1..])?;
            let hashed = pss_hash(h, data, &db[pos + 1..]);
            mgf(h, &hashed, db);
            db[0] &= 255 >> ((8 - nbits % 8) % 8);
            em[k - 1 - h.bytes()..k - 1].copy_from_slice(&hashed);
            em[k - 1] = 0xbc;
            em
        }
        _ => return Err(ACCESS),
    };
    transform(key, &em, Some(rng))
}
pub(crate) fn verify(
    key: &KeyMaterial,
    kind: RsaAlgKind,
    h: HashAlg,
    p: &SignParams,
    sig: &[u8],
    data: &[u8],
) -> Result<bool> {
    if !matches!((kind, p), (RsaAlgKind::Pkcs1, SignParams::Pkcs1) | (RsaAlgKind::Pss, SignParams::Pss { .. })) {
        return Err(ACCESS);
    }
    let Ok(mut em) = transform(key, sig, None) else { return Ok(false) };
    let k = em.len();
    if let SignParams::Pss { salt_length } = p {
        let nbits = bits(&read(modulus(key)?.0)?) - 1;
        let len = nbits.div_ceil(8);
        let mask = 255 >> ((8 - nbits % 8) % 8);
        if em[..k - len].iter().any(|b| *b != 0) || em[k - len] & !mask != 0 || em[k - 1] != 0xbc {
            return Ok(false);
        }
        let (db, hashed) = em[k - len..k - 1].split_at_mut(len - 1 - h.bytes());
        if *salt_length >= db.len() {
            return Ok(false);
        }
        mgf(h, hashed, db);
        db[0] &= mask;
        let pos = db.len() - salt_length - 1;
        Ok(db[..pos].iter().all(|v| *v == 0) && db[pos] == 1 && ct_eq(hashed, &pss_hash(h, data, &db[pos + 1..])))
    } else {
        Ok(ct_eq(&em, &pkcs1(h, data, k)?))
    }
}

#[test]
fn montgomery_carries_and_partial_exponent_windows() {
    // Independently computed (n - 2)^e mod n for dense and short top limbs.
    let words = |v: u128| read(&v.to_be_bytes()).unwrap();
    let e = words(0x1_fedc_ba98_7654_3210);
    for (n, expected) in [
        (u128::MAX - 158, 0xbc47112f1ffadd8ac43da4fb6ed96557),
        ((1u128 << 67) - 5, 0x70eb860b545f37b62),
    ] {
        let field = Field::new(words(n), 2);
        let x = field.mont(&words(n - 2));
        assert_eq!(field.normal(&field.mul(&x, &x)), small(4, 2));
        assert_eq!(field.normal(&field.pow(&x, &[0; 2], 65)), small(1, 2));
        assert_eq!(field.normal(&field.pow(&x, &e, 65)), words(expected));
    }
}

#[test]
fn prime_search_rejects_shared_exponent_factors() {
    fn sample(out: &mut [u8]) -> std::io::Result<()> {
        thread_local! { static STEP: std::cell::Cell<u16> = const { std::cell::Cell::new(0) }; }
        let value: u16 = STEP.with(|step| match step.replace(step.get() + 1) {
            0 => 769, // prime, but 3 divides 768
            1 => 773,
            _ => 2,
        });
        out.copy_from_slice(&value.to_be_bytes());
        Ok(())
    }
    assert_eq!(prime(10, &small(3, 1), sample, &SubtleEngine::default()).unwrap(), small(773, 1));
}

#[test]
fn public_operation_across_limb_boundaries() {
    // (n - 2)^3 mod n = n - 8, including a partially filled top word.
    for width in [4097, 8192, MAX_RSA_BITS] {
        let mut n = vec![255; width.div_ceil(8)];
        n[0] >>= (8 - width % 8) % 8;
        let mut input = n.clone();
        let mut expected = n.clone();
        *input.last_mut().unwrap() -= 2;
        *expected.last_mut().unwrap() -= 8;
        let key = KeyMaterial::RsaPublic { n, e: vec![3] };
        assert_eq!(transform(&key, &input, None).unwrap(), expected);
    }
    assert!(check_parameters(MAX_RSA_BITS as u16, &[1, 0, 1]).is_ok());
    assert!(check_parameters(MAX_RSA_BITS as u16 + 1, &[1, 0, 1]).is_err());
    assert!(public_bits(&vec![255; MAX_RSA_BITS / 8 + 1], &[3]).is_err());
}

#[test]
fn wide_crt_signature_with_unequal_prime_widths() {
    // Mersenne primes of known, unequal lengths avoid running a prime search.
    fn mersenne(bits: usize) -> (Words, usize) {
        let mut words = vec![u64::MAX; bits.div_ceil(64)];
        *words.last_mut().unwrap() >>= (64 - bits % 64) % 64;
        (words, bits)
    }
    fn blind(out: &mut [u8]) -> std::io::Result<()> {
        out.fill(0);
        *out.last_mut().unwrap() = 2;
        Ok(())
    }
    let (pk, sk) = from_primes(mersenne(2203), mersenne(2281), &[1, 0, 1]).unwrap().unwrap();
    validate_private(&sk).unwrap();
    let (kind, hash, params) = (RsaAlgKind::Pkcs1, HashAlg::Sha256, SignParams::Pkcs1);
    let sig = sign(&sk, kind, hash, &params, b"wide", blind).unwrap();
    assert_eq!(sig.len(), 4484usize.div_ceil(8));
    assert!(verify(&pk, kind, hash, &params, &sig, b"wide").unwrap());
    assert!(!verify(&pk, kind, hash, &params, &sig, b"other").unwrap());
}

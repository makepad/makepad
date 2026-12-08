//! RFC 8017. Secret operands use a public limb width throughout Montgomery arithmetic.
//! Blind the input modulo the public modulus before splitting into its CRT residues.
use crate::{
    ct_eq, digest, random, HashAlg, KeyMaterial, Result, RngFn, SecretBytes, SignParams, SubtleEngine, ACCESS, DATA, OP,
};
use makepad_os_net::rsa::BigUint4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RsaAlgKind {
    Oaep,
    Pss,
    Pkcs1,
}

type Words = [u64; 64];
const ZERO: Words = [0; 64];
const ONE: Words = {
    let mut w = ZERO;
    w[0] = 1;
    w
};

fn read(bytes: &[u8]) -> Result<Words> {
    if bytes.len() > 512 {
        return Err(DATA);
    }
    let mut w = ZERO;
    for (i, &b) in bytes.iter().rev().enumerate() {
        w[i / 8] |= u64::from(b) << (8 * (i % 8))
    }
    Ok(w)
}
fn write(w: &Words, n: usize) -> Vec<u8> {
    (0..n).rev().map(|i| (w[i / 8] >> (8 * (i % 8))) as u8).collect()
}
fn minimal(bytes: &[u8]) -> &[u8] {
    &bytes[bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len())..]
}
fn bits(w: &Words) -> usize {
    BigUint4096 { limbs: *w, len: w.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1) }.bit_len()
}
fn small(n: u64) -> Words {
    let mut w = ZERO;
    w[0] = n;
    w
}
fn add(a: &Words, b: &Words, k: usize) -> (Words, u64) {
    let mut w = ZERO;
    let mut c = 0u128;
    for i in 0..k {
        c += u128::from(a[i]) + u128::from(b[i]);
        w[i] = c as u64;
        c >>= 64
    }
    (w, c as u64)
}
fn sub(a: &Words, b: &Words, k: usize) -> (Words, u64) {
    let mut w = ZERO;
    let mut c = false;
    for i in 0..k {
        let (d, b1) = a[i].overflowing_sub(b[i]);
        let (d, b2) = d.overflowing_sub(c as u64);
        w[i] = d;
        c = b1 | b2;
    }
    (w, c as u64)
}
fn select(a: &Words, b: &Words, bit: u64, k: usize) -> Words {
    let mask = 0u64.wrapping_sub(std::hint::black_box(bit));
    let mut w = ZERO;
    for i in 0..k {
        w[i] = b[i] ^ ((a[i] ^ b[i]) & mask)
    }
    w
}
fn equal(a: &Words, b: &Words, k: usize) -> bool {
    a[..k].iter().zip(&b[..k]).fold(0, |v, (a, b)| v | (a ^ b)) == 0
}
fn reduce(w: &Words, carry: u64, n: &Words, k: usize) -> (Words, u64) {
    let (d, borrow) = sub(w, n, k);
    let take = carry | (1 - borrow);
    (select(&d, w, take, k), take)
}
fn sub_mod(a: &Words, b: &Words, n: &Words, k: usize) -> Words {
    let (d, borrow) = sub(a, b, k);
    select(&add(&d, n, k).0, &d, borrow, k)
}
/// Binary long division, including the leading zero limbs of the dividend.
fn divide(a: &[u64], abits: usize, n: &Words, k: usize) -> (Words, Words) {
    let mut q = ZERO;
    let mut r = ZERO;
    for i in (0..abits).rev() {
        let (mut doubled, carry) = add(&r, &r, k);
        doubled[0] |= (a[i / 64] >> (i % 64)) & 1;
        let (next, take) = reduce(&doubled, carry, n, k);
        r = next;
        if i < 4096 {
            q[i / 64] |= take << (i % 64);
        }
    }
    (q, r)
}
fn wide_mul(a: &Words, ka: usize, b: &Words, kb: usize) -> [u64; 129] {
    let mut t = [0; 129];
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
fn product(a: &Words, ka: usize, b: &Words, kb: usize) -> Result<Words> {
    let t = wide_mul(a, ka, b, kb);
    if t[64..].iter().fold(0, |acc, v| acc | v) != 0 {
        return Err(DATA);
    }
    Ok(t[..64].try_into().unwrap())
}
struct Field {
    modulus: BigUint4096,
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
        let mut rr = ONE;
        let mut one = ZERO;
        for pass in 0..2 {
            for _ in 0..64 * k {
                let (w, c) = add(&rr, &rr, k);
                rr = reduce(&w, c, &n, k).0
            }
            if pass == 0 {
                one = rr
            }
        }
        Self { modulus: BigUint4096 { limbs: n, len: k }, k, factor: inv.wrapping_neg(), rr, one }
    }
    fn mul(&self, a: &Words, b: &Words) -> Words {
        let k = self.k;
        let mut t = wide_mul(a, k, b, k);
        for i in 0..k {
            let m = t[i].wrapping_mul(self.factor);
            let mut c = 0u128;
            for j in 0..k {
                c += u128::from(m) * u128::from(self.modulus.limbs[j]) + u128::from(t[i + j]);
                t[i + j] = c as u64;
                c >>= 64;
            }
            for w in &mut t[i + k..=2 * k] {
                c += u128::from(*w);
                *w = c as u64;
                c >>= 64
            }
        }
        let mut w = ZERO;
        w[..k].copy_from_slice(&t[k..2 * k]);
        reduce(&w, t[2 * k], &self.modulus.limbs, k).0
    }
    fn mont(&self, w: &Words) -> Words {
        self.mul(w, &self.rr)
    }
    fn normal(&self, w: &Words) -> Words {
        self.mul(w, &ONE)
    }
    fn pow(&self, base: &Words, exp: &Words, nbits: usize) -> Words {
        let mut acc = self.one;
        for i in (0..nbits).rev() {
            let sq = self.mul(&acc, &acc);
            acc = select(&self.mul(&sq, base), &sq, (exp[i / 64] >> (i % 64)) & 1, self.k);
        }
        acc
    }
    fn sample(&self, nbits: usize, rng: RngFn) -> Result<Words> {
        let mut buf = vec![0; nbits.div_ceil(8)];
        loop {
            random(rng, &mut buf)?;
            buf[0] &= 0xff >> ((8 - nbits % 8) % 8);
            let r = read(&buf)?;
            if (sub(&r, &self.modulus.limbs, self.k).1 == 1) & !equal(&r, &ZERO, self.k) {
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
fn half_mod(a: &Words, e: &Words, k: usize) -> Words {
    let (sum, c) = add(a, e, k);
    let odd = a[0] & 1;
    half(select(&sum, a, odd, k), c & odd, k)
}
/// Find d with ed = 1 mod phi. Invert phi modulo the public odd exponent first.
/// Each active binary-GCD step halves one operand, decreasing the sum of their
/// bit lengths. The loop bound depends only on e. The coefficient of the surviving
/// gcd is the inverse, and (1 + phi * (-inverse mod e)) / e is an exact division.
fn private_exponent(phi: &Words, k: usize, e: &Words) -> Option<Words> {
    let ebits = bits(e);
    let ek = ebits.div_ceil(64);
    let mut u = divide(phi, k * 64, e, ek).1;
    let mut v = *e;
    let (mut x, mut y) = (ONE, ZERO);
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
    let u_is_one = equal(&u, &ONE, ek);
    if !(u_is_one | equal(&v, &ONE, ek)) {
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
fn prime(nbits: usize, rng: RngFn, engine: &SubtleEngine) -> Result<Words> {
    let k = nbits.div_ceil(64);
    let mut buf = vec![0; nbits.div_ceil(8)];
    'candidate: loop {
        engine.check_active()?;
        random(rng, &mut buf)?;
        let mut n = read(&buf)?;
        let top = (nbits - 1) % 64;
        n[k - 1] &= u64::MAX >> (63 - top);
        for i in [nbits - 1, nbits - 2, 0] {
            n[i / 64] |= 1 << (i % 64)
        }
        for p in [
            3u64, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97, 101, 103,
            107, 109, 113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181, 191, 193, 197, 199, 211, 223,
            227, 229, 233, 239, 241, 251,
        ] {
            let rem = n[..k].iter().rev().fold(0u128, |r, &v| ((r << 64) | u128::from(v)) % u128::from(p));
            if rem == 0 {
                continue 'candidate;
            }
        }
        let field = Field::new(n, k);
        let minus_one = sub(&n, &ONE, k).0;
        let neg = field.mont(&minus_one);
        let mut d = minus_one;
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
            while equal(&a, &ONE, k) || equal(&a, &minus_one, k) {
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
        return Ok(n);
    }
}
pub(crate) fn generate(
    length: u16,
    exponent: &[u8],
    rng: RngFn,
    engine: &SubtleEngine,
) -> Result<(KeyMaterial, KeyMaterial)> {
    let length = usize::from(length);
    let e = minimal(exponent);
    let ew = read(e)?;
    if !(1024..=4096).contains(&length) || bits(&ew) < 2 || bits(&ew) >= length || ew[0] & 1 == 0 {
        return Err(OP);
    }
    let lp = length.div_ceil(2);
    let lq = length / 2;
    let (kp, kq, k) = (lp.div_ceil(64), lq.div_ceil(64), length.div_ceil(64));
    loop {
        let p = prime(lp, rng, engine)?;
        let q = prime(lq, rng, engine)?;
        if equal(&p, &q, kp) {
            continue;
        }
        let pm = sub(&p, &ONE, kp).0;
        let qm = sub(&q, &ONE, kq).0;
        let phi = product(&pm, kp, &qm, kq)?;
        let Some(d) = private_exponent(&phi, k, &ew) else { continue };
        let n = write(&product(&p, kp, &q, kq)?, length.div_ceil(8));
        let fp = Field::new(p, kp);
        let qi = fp.normal(&fp.pow(&fp.mont(&divide(&q, lq, &p, kp).1), &sub(&pm, &ONE, kp).0, lp));
        let secret = |w: &Words, width: usize| SecretBytes::new(write(w, width.div_ceil(8)));
        let private = KeyMaterial::RsaPrivate {
            n: n.clone(),
            e: e.to_vec(),
            d: secret(&d, length),
            p: secret(&p, lp),
            q: secret(&q, lq),
            dp: secret(&divide(&d, length, &pm, kp).1, lp),
            dq: secret(&divide(&d, length, &qm, kq).1, lq),
            qi: secret(&qi, lp),
        };
        return Ok((KeyMaterial::RsaPublic { n, e: e.to_vec() }, private));
    }
}
pub(crate) fn public_bits(n: &[u8], e: &[u8]) -> Result<usize> {
    let n = read(n)?;
    let e = read(e)?;
    let size = bits(&n);
    if !(1024..=4096).contains(&size) || n[0] & 1 == 0 || e[0] & 1 == 0 || bits(&e) < 2 || sub(&e, &n, 64).1 == 0 {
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
    if bits(&p) < 2 || bits(&q) < 2 || p[0] & q[0] & 1 == 0 || equal(&p, &q, k) || product(&p, kp, &q, kq)? != read(n)?
    {
        return Err(DATA);
    }
    let d = read(&d.0)?;
    let e = read(e)?;
    if sub(&d, &read(n)?, 64).1 == 0 {
        return Err(DATA);
    }
    for (prime, width, expected) in [(&p, kp, dp), (&q, kq, dq)] {
        let m = sub(prime, &ONE, width).0;
        let r = divide(&d, k * 64, &m, width).1;
        if r != read(&expected.0)? {
            return Err(DATA);
        }
        let mut v = ZERO;
        for i in (0..bits(&e)).rev() {
            let (a, c) = add(&v, &v, width);
            v = reduce(&a, c, &m, width).0;
            if e[i / 64] >> (i % 64) & 1 != 0 {
                let (a, c) = add(&v, &r, width);
                v = reduce(&a, c, &m, width).0
            }
        }
        if v != ONE {
            return Err(DATA);
        }
    }
    let fp = Field::new(p, kp);
    let qi = read(&qi.0)?;
    if sub(&qi, &p, 64).1 == 0 || fp.mul(&fp.mont(&divide(&q, kq * 64, &p, kp).1), &qi) != ONE {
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
    let width = n.len();
    let k = width.div_ceil(8);
    let (n, e) = (read(n)?, read(e)?);
    let c = read(input)?;
    if input.len() != width || sub(&c, &n, k).1 == 0 {
        return Err(OP);
    }
    let modulus = Field::new(n, k);
    let ebits = bits(&e);
    let public = |v: &Words| modulus.normal(&modulus.pow(&modulus.mont(v), &e, ebits));
    let Some(rng) = private else { return Ok(write(&public(&c), width)) };
    let KeyMaterial::RsaPrivate { p, q, dp, dq, qi, .. } = key else { return Err(ACCESS) };
    let prime_field = |v: &SecretBytes| -> Result<Field> { Ok(Field::new(read(v.as_bytes())?, v.0.len().div_ceil(8))) };
    let (fp, fq) = (prime_field(p)?, prime_field(q)?);
    let residue = |v: &Words, f: &Field| divide(v, k * 64, &f.modulus.limbs, f.k).1;
    let (r, rp, rq) = loop {
        let r = modulus.sample(modulus.modulus.bit_len(), rng)?;
        let rp = residue(&r, &fp);
        let rq = residue(&r, &fq);
        if !(equal(&rp, &ZERO, fp.k) | equal(&rq, &ZERO, fq.k)) {
            break (r, rp, rq);
        }
    };
    let blinded = modulus.mul(&modulus.mont(&public(&r)), &c);
    let unblind = |f: &Field, d: &SecretBytes, blind_factor: &Words| -> Result<Words> {
        let m = f.pow(&f.mont(&residue(&blinded, f)), &read(&d.0)?, f.k * 64);
        let inverse = f.pow(&f.mont(blind_factor), &sub(&f.modulus.limbs, &small(2), f.k).0, f.k * 64);
        Ok(f.normal(&f.mul(&m, &inverse)))
    };
    let mp = unblind(&fp, dp, &rp)?;
    let mq = unblind(&fq, dq, &rq)?;
    let delta = sub_mod(&mp, &divide(&mq, fq.k * 64, &fp.modulus.limbs, fp.k).1, &fp.modulus.limbs, fp.k);
    let h = fp.mul(&fp.mont(&delta), &read(&qi.0)?);
    let m = add(&product(&h, fp.k, &fq.modulus.limbs, fq.k)?, &mq, k).0;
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
            let nbits = bits(&read(n)?) - 1;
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

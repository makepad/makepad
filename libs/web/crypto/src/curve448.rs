//! Curve448: X448 (RFC 7748 §5) and Ed448 (RFC 8032 §5.2). Field and point work on secret
//! scalars runs without secret-dependent branches or indices.

use crate::keccak::Sponge;

/// GF(2^448 - 2^224 - 1) in eight 56-bit limbs.
#[derive(Clone, Copy)]
struct Fe([u64; 8]);

const MASK: u64 = (1 << 56) - 1;

impl Fe {
    const ZERO: Fe = Fe([0; 8]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0, 0, 0, 0]);

    fn small(n: u64) -> Fe {
        let mut l = [0; 8];
        l[0] = n;
        Fe(l)
    }
    fn decimal(digits: &str) -> Fe {
        let ten = Fe::small(10);
        digits.bytes().fold(Fe::ZERO, |acc, d| acc.mul(ten).add(Fe::small(u64::from(d - b'0'))))
    }
    /// Brings every limb to about 56 bits; `2^448 = 2^224 + 1` folds the top carry.
    fn carry(mut c: [u128; 8]) -> Fe {
        for _ in 0..2 {
            for i in 0..7 {
                c[i + 1] += c[i] >> 56;
                c[i] &= u128::from(MASK);
            }
            let top = c[7] >> 56;
            c[7] &= u128::from(MASK);
            c[0] += top;
            c[4] += top;
        }
        Fe(core::array::from_fn(|i| c[i] as u64))
    }
    fn add(self, o: Fe) -> Fe {
        Fe::carry(core::array::from_fn(|i| u128::from(self.0[i]) + u128::from(o.0[i])))
    }
    fn sub(self, o: Fe) -> Fe {
        Fe::carry(core::array::from_fn(|i| {
            // 4p, so that no limb underflows.
            let p4 = 4 * if i == 4 { MASK - 1 } else { MASK };
            u128::from(self.0[i] + p4 - o.0[i])
        }))
    }
    fn mul(self, o: Fe) -> Fe {
        let mut t = [0u128; 15];
        for i in 0..8 {
            for j in 0..8 {
                t[i + j] += u128::from(self.0[i]) * u128::from(o.0[j]);
            }
        }
        for i in (8..15).rev() {
            let v = t[i];
            t[i - 8] += v;
            t[i - 4] += v;
        }
        Fe::carry(core::array::from_fn(|i| t[i]))
    }
    fn square(self) -> Fe {
        self.mul(self)
    }
    /// A public exponent, given little-endian.
    fn pow(self, exponent: &[u8; 56]) -> Fe {
        let mut r = Fe::ONE;
        for i in (0..448).rev() {
            r = r.square();
            if exponent[i / 8] >> (i % 8) & 1 == 1 {
                r = r.mul(self);
            }
        }
        r
    }
    /// `p - 2`, so 0 inverts to 0.
    fn invert(self) -> Fe {
        let mut e = [0xff; 56];
        e[0] = 0xfd;
        e[28] = 0xfe;
        self.pow(&e)
    }
    fn from_bytes(b: &[u8; 56]) -> Fe {
        Fe(core::array::from_fn(|i| b[7 * i..7 * i + 7].iter().rev().fold(0, |v, &x| (v << 8) | u64::from(x))))
    }
    /// The canonical encoding.
    fn to_bytes(self) -> [u8; 56] {
        let l = Fe::carry(core::array::from_fn(|i| u128::from(self.0[i]))).0;
        // l >= p exactly when l + 2^224 + 1 carries out of 448 bits.
        let mut t = l;
        let mut carry = 1;
        for (i, x) in t.iter_mut().enumerate() {
            let v = *x + carry + u64::from(i == 4);
            *x = v & MASK;
            carry = v >> 56;
        }
        let r = Fe::select(Fe(l), Fe(t), carry);
        core::array::from_fn(|i| (r.0[i / 7] >> (8 * (i % 7))) as u8)
    }
    /// `if flag { b } else { a }` without a branch.
    fn select(a: Fe, b: Fe, flag: u64) -> Fe {
        let mask = 0u64.wrapping_sub(flag & 1);
        Fe(core::array::from_fn(|i| a.0[i] ^ (mask & (a.0[i] ^ b.0[i]))))
    }
    fn equals(self, o: Fe) -> bool {
        self.to_bytes() == o.to_bytes()
    }
}

/// X448 of a clamped scalar and a `u` coordinate.
pub(crate) fn x448(scalar: &[u8; 56], u: &[u8; 56]) -> [u8; 56] {
    let mut k = *scalar;
    k[0] &= 252;
    k[55] |= 128;
    let x1 = Fe::from_bytes(u);
    let (mut x2, mut z2, mut x3, mut z3) = (Fe::ONE, Fe::ZERO, x1, Fe::ONE);
    let mut swap = 0u64;
    for t in (0..448).rev() {
        let bit = u64::from(k[t / 8] >> (t % 8) & 1);
        swap ^= bit;
        (x2, x3) = (Fe::select(x2, x3, swap), Fe::select(x3, x2, swap));
        (z2, z3) = (Fe::select(z2, z3, swap), Fe::select(z3, z2, swap));
        swap = bit;
        let a = x2.add(z2);
        let aa = a.square();
        let b = x2.sub(z2);
        let bb = b.square();
        let e = aa.sub(bb);
        let da = x3.sub(z3).mul(a);
        let cb = x3.add(z3).mul(b);
        x3 = da.add(cb).square();
        z3 = x1.mul(da.sub(cb).square());
        x2 = aa.mul(bb);
        z2 = e.mul(aa.add(Fe::small(39081).mul(e)));
    }
    let x2 = Fe::select(x2, x3, swap);
    let z2 = Fe::select(z2, z3, swap);
    x2.mul(z2.invert()).to_bytes()
}
pub(crate) fn x448_public(secret: &[u8; 56]) -> [u8; 56] {
    let mut base = [0; 56];
    base[0] = 5;
    x448(secret, &base)
}

/// Projective coordinates on x^2 + y^2 = 1 + d x^2 y^2 with d = -39081.
#[derive(Clone, Copy)]
struct Point {
    x: Fe,
    y: Fe,
    z: Fe,
}

fn d() -> Fe {
    Fe::ZERO.sub(Fe::small(39081))
}

impl Point {
    const IDENTITY: Point = Point { x: Fe::ZERO, y: Fe::ONE, z: Fe::ONE };

    fn base() -> Point {
        let y = Fe::decimal(
            "298819210078481492676017930443930673437544040154080242095928241372331506189835876003536878655418784733\
             982303233503462500531545062832660",
        );
        let mut encoded = [0; 57];
        encoded[..56].copy_from_slice(&y.to_bytes());
        Point::decode(&encoded).unwrap_or(Point::IDENTITY)
    }
    /// The complete addition law; it doubles too.
    fn add(self, o: Point) -> Point {
        let a = self.z.mul(o.z);
        let b = a.square();
        let c = self.x.mul(o.x);
        let dd = self.y.mul(o.y);
        let e = d().mul(c).mul(dd);
        let f = b.sub(e);
        let g = b.add(e);
        let h = self.x.add(self.y).mul(o.x.add(o.y));
        Point { x: a.mul(f).mul(h.sub(c).sub(dd)), y: a.mul(g).mul(dd.sub(c)), z: f.mul(g) }
    }
    fn mul(self, scalar: &[u8]) -> Point {
        let mut r = Point::IDENTITY;
        for i in (0..scalar.len() * 8).rev() {
            r = r.add(r);
            let sum = r.add(self);
            let bit = u64::from(scalar[i / 8] >> (i % 8) & 1);
            r = Point {
                x: Fe::select(r.x, sum.x, bit),
                y: Fe::select(r.y, sum.y, bit),
                z: Fe::select(r.z, sum.z, bit),
            };
        }
        r
    }
    fn neg(self) -> Point {
        Point { x: Fe::ZERO.sub(self.x), ..self }
    }
    fn encode(self) -> [u8; 57] {
        let zi = self.z.invert();
        let mut out = [0; 57];
        out[..56].copy_from_slice(&self.y.mul(zi).to_bytes());
        out[56] = (self.x.mul(zi).to_bytes()[0] & 1) << 7;
        out
    }
    fn decode(b: &[u8; 57]) -> Option<Point> {
        let y_bytes: [u8; 56] = b[..56].try_into().unwrap();
        let y = Fe::from_bytes(&y_bytes);
        if b[56] & 0x7f != 0 || y.to_bytes() != y_bytes {
            return None;
        }
        let y2 = y.square();
        let u = y2.sub(Fe::ONE);
        let v = d().mul(y2).sub(Fe::ONE);
        let u3v = u.square().mul(u).mul(v);
        let u5v3 = u3v.mul(u.square()).mul(v.square());
        // (p - 3) / 4 = 2^446 - 2^222 - 1.
        let mut e = [0xff; 56];
        e[55] = 0x3f;
        e[27] = 0xbf;
        let mut x = u3v.mul(u5v3.pow(&e));
        if !v.mul(x.square()).equals(u) {
            return None;
        }
        let sign = b[56] >> 7;
        if x.equals(Fe::ZERO) && sign == 1 {
            return None;
        }
        if x.to_bytes()[0] & 1 != sign {
            x = Fe::ZERO.sub(x);
        }
        Some(Point { x, y, z: Fe::ONE })
    }
    /// Whether the cofactor 4 sends the point to the identity.
    fn has_small_order(self) -> bool {
        let two = self.add(self);
        let four = two.add(two);
        four.x.equals(Fe::ZERO) && four.y.equals(four.z)
    }
}

// Scalars modulo the group order L, as little-endian 64-bit words.
const L: [u64; 7] = [
    0x2378c292ab5844f3,
    0x216cc2728dc58f55,
    0xc44edb49aed63690,
    0xffffffff7cca23e9,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0x3fffffffffffffff,
];

/// `a - L` and whether that borrowed.
fn sub_order(a: &[u64; 7]) -> ([u64; 7], u64) {
    let mut borrow = 0;
    let out = core::array::from_fn(|i| {
        let (d, b1) = a[i].overflowing_sub(L[i]);
        let (d, b2) = d.overflowing_sub(borrow);
        borrow = u64::from(b1 | b2);
        d
    });
    (out, borrow)
}
/// Bit-serial reduction of a little-endian number of any length.
fn reduce(words: &[u64]) -> [u64; 7] {
    let mut r = [0u64; 7];
    for i in (0..words.len() * 64).rev() {
        let mut carry = words[i / 64] >> (i % 64) & 1;
        for w in &mut r {
            let next = *w >> 63;
            *w = *w << 1 | carry;
            carry = next;
        }
        let (d, borrow) = sub_order(&r);
        let mask = borrow.wrapping_sub(1);
        r = core::array::from_fn(|j| r[j] ^ (mask & (r[j] ^ d[j])));
    }
    r
}
fn words<const N: usize>(bytes: &[u8]) -> [u64; N] {
    let mut w = [0; N];
    for (i, &b) in bytes.iter().enumerate() {
        w[i / 8] |= u64::from(b) << (8 * (i % 8));
    }
    w
}
fn scalar_bytes(w: &[u64; 7]) -> [u8; 57] {
    core::array::from_fn(|i| if i < 56 { (w[i / 8] >> (8 * (i % 8))) as u8 } else { 0 })
}

const DOM4: &[u8] = b"SigEd448\0\0";

fn hash(parts: &[&[u8]]) -> [u8; 114] {
    let mut s = Sponge::shake(256);
    for p in parts {
        s.absorb(p);
    }
    let mut out = [0; 114];
    s.squeeze_into(&mut out);
    out
}
/// The clamped scalar and the nonce prefix of a secret key.
fn expand(secret: &[u8; 57]) -> ([u8; 57], [u8; 57]) {
    let h = hash(&[secret]);
    let mut s: [u8; 57] = h[..57].try_into().unwrap();
    s[0] &= 252;
    s[55] |= 128;
    s[56] = 0;
    (s, h[57..].try_into().unwrap())
}
pub(crate) fn ed448_public(secret: &[u8; 57]) -> [u8; 57] {
    Point::base().mul(&expand(secret).0).encode()
}
pub(crate) fn ed448_sign(secret: &[u8; 57], message: &[u8]) -> [u8; 114] {
    let (s, prefix) = expand(secret);
    let base = Point::base();
    let public = base.mul(&s).encode();
    let r = reduce(&words::<15>(&hash(&[DOM4, &prefix, message])));
    let big_r = base.mul(&scalar_bytes(&r)).encode();
    let k = reduce(&words::<15>(&hash(&[DOM4, &big_r, &public, message])));
    // r + k * s, then reduced.
    let s = words::<8>(&s);
    let mut product = [0u64; 16];
    for (i, &a) in k.iter().enumerate() {
        let mut carry = 0u128;
        for (j, &b) in s.iter().enumerate() {
            let v = u128::from(a) * u128::from(b) + u128::from(product[i + j]) + carry;
            product[i + j] = v as u64;
            carry = v >> 64;
        }
        product[i + s.len()] = carry as u64;
    }
    let mut carry = 0u128;
    for (i, w) in product.iter_mut().enumerate() {
        let v = u128::from(*w) + u128::from(r.get(i).copied().unwrap_or(0)) + carry;
        *w = v as u64;
        carry = v >> 64;
    }
    let mut signature = [0; 114];
    signature[..57].copy_from_slice(&big_r);
    signature[57..].copy_from_slice(&scalar_bytes(&reduce(&product)));
    signature
}
/// Strict verification: `S < L`, canonical encodings, and no small-order `A` or `R`.
pub(crate) fn ed448_verify(public: &[u8; 57], message: &[u8], signature: &[u8]) -> bool {
    let Ok(signature) = <&[u8; 114]>::try_from(signature) else { return false };
    let r_bytes: [u8; 57] = signature[..57].try_into().unwrap();
    let s = words::<7>(&signature[57..113]);
    if signature[113] != 0 || sub_order(&s).1 == 0 {
        return false;
    }
    let (Some(a), Some(r)) = (Point::decode(public), Point::decode(&r_bytes)) else { return false };
    if a.has_small_order() || r.has_small_order() {
        return false;
    }
    let k = reduce(&words::<15>(&hash(&[DOM4, &r_bytes, public, message])));
    Point::base().mul(&signature[57..]).add(a.neg().mul(&scalar_bytes(&k))).encode() == r_bytes
}

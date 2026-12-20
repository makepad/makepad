use crate::{digest, hmac, random, HashAlg, KeyMaterial, Result, RngFn, SecretBytes, DATA};
use makepad_os_net::crypto::p256_ecdh;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EcAlgKind {
    Ecdh,
    Ecdsa,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedCurve {
    P256,
    P384,
    P521,
}
impl NamedCurve {
    pub fn bytes(self) -> usize {
        match self {
            Self::P256 => 32,
            Self::P384 => 48,
            Self::P521 => 66,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::P256 => "P-256",
            Self::P384 => "P-384",
            Self::P521 => "P-521",
        }
    }
}

type Uint<const L: usize> = [u64; L];
struct Modulus<const L: usize> {
    m: Uint<L>,
    rr: Uint<L>,
    factor: u64,
}
struct Group<const L: usize> {
    /// The size of the field and of the order, in bits.
    bits: usize,
    p: Modulus<L>,
    n: Modulus<L>,
    b: Uint<L>,
    gx: Uint<L>,
    gy: Uint<L>,
}
#[derive(Clone, Copy)]
struct Point<const L: usize> {
    x: Uint<L>,
    y: Uint<L>,
    z: Uint<L>,
}
fn small<const L: usize>(n: u64) -> Uint<L> {
    let mut out = [0; L];
    out[0] = n;
    out
}
fn uint<const L: usize>(bytes: &[u8]) -> Uint<L> {
    let mut out = [0; L];
    for (i, &b) in bytes.iter().rev().enumerate() {
        out[i / 8] |= u64::from(b) << (8 * (i % 8))
    }
    out
}
fn bytes<const L: usize>(v: Uint<L>) -> Vec<u8> {
    v.into_iter().rev().flat_map(u64::to_be_bytes).collect()
}
const P256: Group<4> = Group {
    bits: 256,
    p: Modulus {
        m: [0xffffffffffffffff, 0x00000000ffffffff, 0, 0xffffffff00000001],
        rr: [3, 0xfffffffbffffffff, 0xfffffffffffffffe, 0x00000004fffffffd],
        factor: 1,
    },
    n: Modulus {
        m: [0xf3b9cac2fc632551, 0xbce6faada7179e84, 0xffffffffffffffff, 0xffffffff00000000],
        rr: [0x83244c95be79eea2, 0x4699799c49bd6fa6, 0x2845b2392b6bec59, 0x66e12d94f3d95620],
        factor: 0xccd1c8aaee00bc4f,
    },
    b: [0x3bce3c3e27d2604b, 0x651d06b0cc53b0f6, 0xb3ebbd55769886bc, 0x5ac635d8aa3a93e7],
    gx: [0xf4a13945d898c296, 0x77037d812deb33a0, 0xf8bce6e563a440f2, 0x6b17d1f2e12c4247],
    gy: [0xcbb6406837bf51f5, 0x2bce33576b315ece, 0x8ee7eb4a7c0f9e16, 0x4fe342e2fe1a7f9b],
};
const P384: Group<6> = Group {
    bits: 384,
    p: Modulus {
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
    },
    n: Modulus {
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
    },
    b: [
        0x2a85c8edd3ec2aef,
        0xc656398d8a2ed19d,
        0x0314088f5013875a,
        0x181d9c6efe814112,
        0x988e056be3f82d19,
        0xb3312fa7e23ee7e4,
    ],
    gx: [
        0x3a545e3872760ab7,
        0x5502f25dbf55296c,
        0x59f741e082542a38,
        0x6e1d3b628ba79b98,
        0x8eb1c71ef320ad74,
        0xaa87ca22be8b0537,
    ],
    gy: [
        0x7a431d7c90ea0e5f,
        0x0a60b1ce1d7e819d,
        0xe9da3113b5f0b8c0,
        0xf8f41dbd289a147c,
        0x5d9e98bf9292dc29,
        0x3617de4a96262c6f,
    ],
};
const P521: Group<9> = Group {
    bits: 521,
    p: Modulus {
        m: [0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff, 0x00000000000001ff],
        rr: [0x0000000000000000, 0x0000400000000000, 0x0000000000000000, 0x0000000000000000, 0x0000000000000000, 0x0000000000000000, 0x0000000000000000, 0x0000000000000000, 0x0000000000000000],
        factor: 0x0000000000000001,
    },
    n: Modulus {
        m: [0xbb6fb71e91386409, 0x3bb5c9b8899c47ae, 0x7fcc0148f709a5d0, 0x51868783bf2f966b, 0xfffffffffffffffa, 0xffffffffffffffff, 0xffffffffffffffff, 0xffffffffffffffff, 0x00000000000001ff],
        rr: [0x137cd04dcf15dd04, 0xf707badce5547ea3, 0x12a78d38794573ff, 0xd3721ef557f75e06, 0xdd6e23d82e49c7db, 0xcff3d142b7756e3e, 0x5bcc6d61a8e567bc, 0x2d8e03d1492d0d45, 0x000000000000003d],
        factor: 0x1d2f5ccd79a995c7,
    },
    b: [0xef451fd46b503f00, 0x3573df883d2c34f1, 0x1652c0bd3bb1bf07, 0x56193951ec7e937b, 0xb8b489918ef109e1, 0xa2da725b99b315f3, 0x929a21a0b68540ee, 0x953eb9618e1c9a1f, 0x0000000000000051],
    gx: [0xf97e7e31c2e5bd66, 0x3348b3c1856a429b, 0xfe1dc127a2ffa8de, 0xa14b5e77efe75928, 0xf828af606b4d3dba, 0x9c648139053fb521, 0x9e3ecb662395b442, 0x858e06b70404e9cd, 0x00000000000000c6],
    gy: [0x88be94769fd16650, 0x353c7086a272c240, 0xc550b9013fad0761, 0x97ee72995ef42640, 0x17afbd17273e662c, 0x98f54449579b4468, 0x5c8a5fb42c7d1bd9, 0x39296a789a3bc004, 0x0000000000000118],
};
fn subtract<const L: usize>(a: Uint<L>, b: Uint<L>) -> (Uint<L>, u64) {
    let mut borrow = 0u64;
    let diff = core::array::from_fn(|i| {
        let (d, b1) = a[i].overflowing_sub(b[i]);
        let (d, b2) = d.overflowing_sub(borrow);
        borrow = u64::from(b1 | b2);
        d
    });
    (diff, borrow)
}

fn add<const L: usize>(a: Uint<L>, b: Uint<L>) -> (Uint<L>, u64) {
    let mut carry = 0u128;
    let sum = core::array::from_fn(|i| {
        let w = u128::from(a[i]) + u128::from(b[i]) + carry;
        carry = w >> 64;
        w as u64
    });
    (sum, carry as u64)
}

/// `a` where `mask` is all ones, `b` where it is 0.
fn select<const L: usize>(mask: u64, a: Uint<L>, b: Uint<L>) -> Uint<L> {
    core::array::from_fn(|i| (a[i] & mask) | (b[i] & !mask))
}

fn is_zero<const L: usize>(v: &Uint<L>) -> bool {
    v.iter().fold(0, |acc, w| acc | w) == 0
}

/// Whether `v` < `m`.
fn below<const L: usize>(v: Uint<L>, m: Uint<L>) -> bool {
    subtract(v, m).1 == 1
}

impl<const L: usize> Modulus<L> {
    /// (carry * 2^(64L) + value) below 2m, reduced below m without a branch.
    fn reduce(&self, value: Uint<L>, carry: u64) -> Uint<L> {
        let (diff, borrow) = subtract(value, self.m);
        let take_diff = carry | (borrow ^ 1);
        select(0u64.wrapping_sub(take_diff), diff, value)
    }

    fn add(&self, a: Uint<L>, b: Uint<L>) -> Uint<L> {
        let (sum, carry) = add(a, b);
        self.reduce(sum, carry)
    }

    fn sub(&self, a: Uint<L>, b: Uint<L>) -> Uint<L> {
        let (diff, borrow) = subtract(a, b);
        let m = self.m.map(|w| w & 0u64.wrapping_sub(borrow));
        add(diff, m).0
    }

    /// Montgomery multiplication: a * b / R mod m.
    fn mul(&self, a: Uint<L>, b: Uint<L>) -> Uint<L> {
        let mut t = [0u64; 19];
        for (i, ai) in a.into_iter().enumerate() {
            let mut carry = 0u128;
            for (j, bj) in b.into_iter().enumerate() {
                let v = u128::from(ai) * u128::from(bj) + u128::from(t[i + j]) + carry;
                t[i + j] = v as u64;
                carry = v >> 64;
            }
            t[i + L] = carry as u64;
        }
        for i in 0..L {
            let q = t[i].wrapping_mul(self.factor);
            let mut carry = 0u128;
            for (j, mj) in self.m.into_iter().enumerate() {
                let v = u128::from(q) * u128::from(mj) + u128::from(t[i + j]) + carry;
                t[i + j] = v as u64;
                carry = v >> 64;
            }
            for limb in &mut t[i + L..=2 * L] {
                let v = u128::from(*limb) + carry;
                *limb = v as u64;
                carry = v >> 64;
            }
        }
        self.reduce(t[L..2 * L].try_into().unwrap(), t[2 * L])
    }

    fn mont(&self, a: Uint<L>) -> Uint<L> {
        self.mul(a, self.rr)
    }

    fn square(&self, a: Uint<L>) -> Uint<L> {
        self.mul(a, a)
    }

    /// Fermat inversion of a Montgomery residue (0 for 0).
    fn inverse(&self, a: Uint<L>) -> Uint<L> {
        self.pow(a, subtract(self.m, small(2)).0)
    }

    /// A Montgomery residue to a public exponent.
    fn pow(&self, a: Uint<L>, exponent: Uint<L>) -> Uint<L> {
        let mut result = self.mont(small(1));
        for i in (0..L * 64).rev() {
            result = self.square(result);
            if (exponent[i / 64] >> (i % 64)) & 1 == 1 {
                result = self.mul(result, a);
            }
        }
        result
    }
}

impl<const L: usize> Group<L> {
    fn identity(&self) -> Point<L> {
        Point { x: small(0), y: self.p.mont(small(1)), z: small(0) }
    }
    fn point(&self, x: Uint<L>, y: Uint<L>) -> Point<L> {
        Point { x: self.p.mont(x), y: self.p.mont(y), z: self.p.mont(small(1)) }
    }
    fn generator(&self) -> Point<L> {
        self.point(self.gx, self.gy)
    }
    /// Complete addition for a = -3 (Renes, Costello, Batina 2015, Algorithm 4): the same
    /// sequence of field operations for every pair of inputs, the identity and P + P
    /// included.
    fn add(&self, left: Point<L>, right: Point<L>) -> Point<L> {
        let b = self.p.mont(self.b);
        let (x1, y1, z1, x2, y2, z2) = (left.x, left.y, left.z, right.x, right.y, right.z);
        let mut t0 = self.p.mul(x1, x2);
        let mut t1 = self.p.mul(y1, y2);
        let mut t2 = self.p.mul(z1, z2);
        let mut t3 = self.p.add(x1, y1);
        let mut t4 = self.p.add(x2, y2);
        t3 = self.p.mul(t3, t4);
        t4 = self.p.add(t0, t1);
        t3 = self.p.sub(t3, t4);
        t4 = self.p.add(y1, z1);
        let mut x3 = self.p.add(y2, z2);
        t4 = self.p.mul(t4, x3);
        x3 = self.p.add(t1, t2);
        t4 = self.p.sub(t4, x3);
        x3 = self.p.add(x1, z1);
        let mut y3 = self.p.add(x2, z2);
        x3 = self.p.mul(x3, y3);
        y3 = self.p.add(t0, t2);
        y3 = self.p.sub(x3, y3);
        let mut z3 = self.p.mul(b, t2);
        x3 = self.p.sub(y3, z3);
        z3 = self.p.add(x3, x3);
        x3 = self.p.add(x3, z3);
        z3 = self.p.sub(t1, x3);
        x3 = self.p.add(t1, x3);
        y3 = self.p.mul(b, y3);
        t1 = self.p.add(t2, t2);
        t2 = self.p.add(t1, t2);
        y3 = self.p.sub(y3, t2);
        y3 = self.p.sub(y3, t0);
        t1 = self.p.add(y3, y3);
        y3 = self.p.add(t1, y3);
        t1 = self.p.add(t0, t0);
        t0 = self.p.add(t1, t0);
        t0 = self.p.sub(t0, t2);
        t1 = self.p.mul(t4, y3);
        t2 = self.p.mul(t0, y3);
        y3 = self.p.mul(x3, z3);
        y3 = self.p.add(y3, t2);
        x3 = self.p.mul(x3, t3);
        x3 = self.p.sub(x3, t1);
        z3 = self.p.mul(t4, z3);
        t1 = self.p.mul(t3, t0);
        z3 = self.p.add(z3, t1);
        Point { x: x3, y: y3, z: z3 }
    }

    fn cswap(swap: u64, a: &mut Point<L>, b: &mut Point<L>) {
        let mask = 0u64.wrapping_sub(swap);
        let (na, nb) = (
            Point { x: select(mask, b.x, a.x), y: select(mask, b.y, a.y), z: select(mask, b.z, a.z) },
            Point { x: select(mask, a.x, b.x), y: select(mask, a.y, b.y), z: select(mask, a.z, b.z) },
        );
        *a = na;
        *b = nb;
    }

    /// `k` times the point: a ladder of 64L steps, each one addition and one doubling, with
    /// a constant-time swap; the same work for every scalar.
    fn mul(&self, point: Point<L>, k: &Uint<L>) -> Point<L> {
        let mut r0 = self.identity();
        let mut r1 = point;
        for i in (0..L * 64).rev() {
            let bit = (k[i / 64] >> (i % 64)) & 1;
            Self::cswap(bit, &mut r0, &mut r1);
            r1 = self.add(r0, r1);
            r0 = self.add(r0, r0);
            Self::cswap(bit, &mut r0, &mut r1);
        }
        r0
    }

    /// The affine coordinates (plain integers), or `None` at infinity.
    fn affine(&self, point: Point<L>) -> Option<(Uint<L>, Uint<L>)> {
        if is_zero(&point.z) {
            return None;
        }
        let zi = self.p.inverse(point.z);
        Some((self.p.mul(self.p.mul(point.x, zi), small(1)), self.p.mul(self.p.mul(point.y, zi), small(1))))
    }

    /// The bytes of a coordinate or a scalar.
    fn size(&self) -> usize {
        self.bits.div_ceil(8)
    }
    fn octets(&self, v: Uint<L>) -> Vec<u8> {
        bytes(v).split_off(8 * L - self.size())
    }
    /// x^3 - 3x + b for a Montgomery residue x.
    fn curve_rhs(&self, x: Uint<L>) -> Uint<L> {
        let p = &self.p;
        let x3 = p.mul(p.square(x), x);
        p.add(p.sub(x3, p.add(x, p.add(x, x))), p.mont(self.b))
    }
    fn decode(&self, data: &[u8]) -> Option<Point<L>> {
        let size = self.size();
        if data.len() != 1 + 2 * size || data[0] != 4 {
            return None;
        }
        let (x, y) = (uint(&data[1..1 + size]), uint(&data[1 + size..]));
        if !below(x, self.p.m) || !below(y, self.p.m) {
            return None;
        }
        let pt = self.point(x, y);
        (self.p.square(pt.y) == self.curve_rhs(pt.x)).then_some(pt)
    }
    /// The uncompressed form of a public point given in either SEC 1 form.
    fn uncompressed(&self, data: &[u8]) -> Option<Vec<u8>> {
        let size = self.size();
        if data.len() == 1 + size && matches!(data[0], 2 | 3) {
            let x = uint(&data[1..]);
            if !below(x, self.p.m) {
                return None;
            }
            // p = 3 mod 4 on these curves: a square root is the (p + 1) / 4 power.
            let mut exponent = add(self.p.m, small(1)).0;
            for _ in 0..2 {
                for i in 0..L {
                    let high = if i + 1 < L { exponent[i + 1] << 63 } else { 0 };
                    exponent[i] = (exponent[i] >> 1) | high;
                }
            }
            let rhs = self.curve_rhs(self.p.mont(x));
            let root = self.p.pow(rhs, exponent);
            if self.p.square(root) != rhs {
                return None;
            }
            let mut y = self.p.mul(root, small(1));
            if y[0] & 1 != u64::from(data[0] & 1) {
                y = self.p.sub(small(0), y);
            }
            return Some([vec![4], self.octets(x), self.octets(y)].concat());
        }
        self.decode(data).map(|_| data.to_vec())
    }
    fn scalar(&self, b: &[u8]) -> Option<Uint<L>> {
        if b.len() != self.size() {
            return None;
        }
        let v = uint(b);
        (!is_zero(&v) & below(v, self.n.m)).then_some(v)
    }
    fn public(&self, d: &[u8]) -> Option<Vec<u8>> {
        let (x, y) = self.affine(self.mul(self.generator(), &self.scalar(d)?))?;
        Some([vec![4], self.octets(x), self.octets(y)].concat())
    }
    fn sign(&self, hash: HashAlg, d: &[u8], msg: &[u8]) -> Option<Vec<u8>> {
        let sk = self.scalar(d)?;
        let n = &self.n;
        let size = self.size();
        let md = digest(hash, msg);
        let e = n.reduce(uint(&md[..md.len().min(size)]), 0);
        let octets = self.octets(e);
        let mut v = vec![1; hash.bytes()];
        let mut k = vec![0; hash.bytes()];
        for separator in [0, 1] {
            k = hmac(hash, &k, &[&v, &[separator], d, &octets]);
            v = hmac(hash, &k, &[&v]);
        }
        loop {
            let mut candidate = Vec::with_capacity(size);
            while candidate.len() < size {
                v = hmac(hash, &k, &[&v]);
                candidate.extend_from_slice(&v[..v.len().min(size - candidate.len())]);
            }
            // RFC 6979 takes the leftmost `bits` bits of the generated octets.
            let excess = size * 8 - self.bits;
            if excess != 0 {
                for i in (0..size).rev() {
                    let high = if i == 0 { 0 } else { candidate[i - 1] << (8 - excess) };
                    candidate[i] = (candidate[i] >> excess) | high;
                }
            }
            if let Some(nonce) = self.scalar(&candidate) {
                let (x, _) = self.affine(self.mul(self.generator(), &nonce))?;
                let r = n.reduce(x, 0);
                let s = n.mul(n.inverse(n.mont(nonce)), n.add(e, n.mul(n.mont(r), sk)));
                if !(is_zero(&r) | is_zero(&s)) {
                    return Some([self.octets(r), self.octets(s)].concat());
                }
            }
            k = hmac(hash, &k, &[&v, &[0]]);
            v = hmac(hash, &k, &[&v]);
        }
    }
    fn verify(&self, hash: HashAlg, q: &[u8], sig: &[u8], msg: &[u8]) -> Option<bool> {
        let size = self.size();
        if sig.len() != 2 * size {
            return None;
        }
        let r = self.scalar(&sig[..size])?;
        let s = self.scalar(&sig[size..])?;
        let q = self.decode(q)?;
        let md = digest(hash, msg);
        let n = &self.n;
        let e = n.reduce(uint(&md[..md.len().min(size)]), 0);
        let w = n.inverse(n.mont(s));
        let pt = self.add(self.mul(self.generator(), &n.mul(e, w)), self.mul(q, &n.mul(r, w)));
        Some(n.reduce(self.affine(pt)?.0, 0) == r)
    }
}
pub(crate) fn public(c: NamedCurve, d: &[u8]) -> Result<Vec<u8>> {
    match c {
        NamedCurve::P256 => P256.public(d),
        NamedCurve::P384 => P384.public(d),
        NamedCurve::P521 => P521.public(d),
    }
    .ok_or(DATA)
}
pub(crate) fn uncompressed(c: NamedCurve, q: &[u8]) -> Result<Vec<u8>> {
    match c {
        NamedCurve::P256 => P256.uncompressed(q),
        NamedCurve::P384 => P384.uncompressed(q),
        NamedCurve::P521 => P521.uncompressed(q),
    }
    .ok_or(DATA)
}
pub(crate) fn generate(curve: NamedCurve, rng: RngFn) -> Result<(KeyMaterial, KeyMaterial)> {
    let mut d = SecretBytes(vec![0; curve.bytes()]);
    loop {
        random(rng, &mut d.0)?;
        if curve == NamedCurve::P521 {
            d.0[0] &= 1;
        }
        if let Ok(q) = public(curve, &d.0) {
            return Ok((
                KeyMaterial::EcPublic { curve, point_uncompressed: q.clone() },
                KeyMaterial::EcPrivate { curve, d, pub_uncompressed: q },
            ));
        }
    }
}
pub(crate) fn agree(c: NamedCurve, d: &[u8], q: &[u8]) -> Result<Vec<u8>> {
    fn shared<const L: usize>(group: &Group<L>, d: &[u8], q: &[u8]) -> Option<Vec<u8>> {
        let pt = group.decode(q)?;
        let s = group.scalar(d)?;
        group.affine(group.mul(pt, &s)).map(|(x, _)| group.octets(x))
    }
    match c {
        NamedCurve::P256 => p256_ecdh(d.try_into().map_err(|_| DATA)?, q.try_into().map_err(|_| DATA)?).map(Vec::from),
        NamedCurve::P384 => shared(&P384, d, q),
        NamedCurve::P521 => shared(&P521, d, q),
    }
    .ok_or(DATA)
}
pub(crate) fn sign(c: NamedCurve, h: HashAlg, d: &[u8], msg: &[u8]) -> Result<Vec<u8>> {
    match c {
        NamedCurve::P256 => P256.sign(h, d, msg),
        NamedCurve::P384 => P384.sign(h, d, msg),
        NamedCurve::P521 => P521.sign(h, d, msg),
    }
    .ok_or(DATA)
}
pub(crate) fn verify(c: NamedCurve, h: HashAlg, q: &[u8], sig: &[u8], msg: &[u8]) -> bool {
    match c {
        NamedCurve::P256 => P256.verify(h, q, sig, msg),
        NamedCurve::P384 => P384.verify(h, q, sig, msg),
        NamedCurve::P521 => P521.verify(h, q, sig, msg),
    }
    .unwrap_or(false)
}

//! Keccak sponge functions: SHA-3 and SHAKE (FIPS 202), cSHAKE and KMAC (SP 800-185),
//! TurboSHAKE and KangarooTwelve (RFC 9861).

const RC: [u64; 24] = [
    0x0000000000000001, 0x0000000000008082, 0x800000000000808a, 0x8000000080008000,
    0x000000000000808b, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
    0x000000000000008a, 0x0000000000000088, 0x0000000080008009, 0x000000008000000a,
    0x000000008000808b, 0x800000000000008b, 0x8000000000008089, 0x8000000000008003,
    0x8000000000008002, 0x8000000000000080, 0x000000000000800a, 0x800000008000000a,
    0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
];
/// Lane visiting order of the combined rho and pi steps, with each rotation.
const PI: [usize; 24] =
    [10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1];
const RHO: [u32; 24] = [1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44];

/// The last `rounds` rounds of Keccak-f[1600].
fn permute(a: &mut [u64; 25], rounds: usize) {
    for rc in &RC[24 - rounds..] {
        let c: [u64; 5] = core::array::from_fn(|x| a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20]);
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                a[x + 5 * y] ^= d;
            }
        }
        let mut carried = a[1];
        for (at, turn) in PI.into_iter().zip(RHO) {
            let next = a[at];
            a[at] = carried.rotate_left(turn);
            carried = next;
        }
        for row in a.chunks_exact_mut(5) {
            let b: [u64; 5] = core::array::from_fn(|x| row[x]);
            for x in 0..5 {
                row[x] = b[x] ^ (!b[(x + 1) % 5] & b[(x + 2) % 5]);
            }
        }
        a[0] ^= rc;
    }
}

/// An incremental sponge: absorb, then squeeze any number of bytes.
#[derive(Clone)]
pub(crate) struct Sponge {
    state: [u64; 25],
    rate: usize,
    at: usize,
    suffix: u8,
    rounds: usize,
    squeezing: bool,
}
impl Sponge {
    fn new(rate: usize, suffix: u8, rounds: usize) -> Self {
        Self { state: [0; 25], rate, at: 0, suffix, rounds, squeezing: false }
    }
    pub(crate) fn sha3(bytes: usize) -> Self {
        Self::new(200 - 2 * bytes, 0x06, 24)
    }
    /// `strength` is 128 or 256.
    pub(crate) fn shake(strength: usize) -> Self {
        Self::new(200 - strength / 4, 0x1f, 24)
    }
    pub(crate) fn turbo(strength: usize, domain: u8) -> Self {
        Self::new(200 - strength / 4, domain, 12)
    }
    pub(crate) fn cshake(strength: usize, name: &[u8], customization: &[u8]) -> Self {
        let mut s = Self::shake(strength);
        if !name.is_empty() || !customization.is_empty() {
            s.suffix = 0x04;
            s.byte_pad(&[name, customization]);
        }
        s
    }
    /// `bytepad(encode_string(s0) || ..., rate)`.
    fn byte_pad(&mut self, strings: &[&[u8]]) {
        self.absorb(&left_encode(self.rate as u64));
        for s in strings {
            self.encode_string(s);
        }
        if self.at != 0 {
            let fill = self.rate - self.at;
            self.absorb(&[0; 200][..fill]);
        }
    }
    fn encode_string(&mut self, s: &[u8]) {
        self.absorb(&left_encode(s.len() as u64 * 8));
        self.absorb(s);
    }
    fn xor(&mut self, at: usize, byte: u8) {
        self.state[at / 8] ^= u64::from(byte) << (8 * (at % 8));
    }
    pub(crate) fn absorb(&mut self, mut data: &[u8]) {
        debug_assert!(!self.squeezing);
        while !data.is_empty() {
            let n = (self.rate - self.at).min(data.len());
            if self.at % 8 == 0 && n >= 8 {
                let words = n / 8;
                for (i, w) in data[..words * 8].chunks_exact(8).enumerate() {
                    self.state[self.at / 8 + i] ^= u64::from_le_bytes(w.try_into().unwrap());
                }
                self.at += words * 8;
                data = &data[words * 8..];
            } else {
                for (i, &b) in data[..n].iter().enumerate() {
                    self.xor(self.at + i, b);
                }
                self.at += n;
                data = &data[n..];
            }
            if self.at == self.rate {
                permute(&mut self.state, self.rounds);
                self.at = 0;
            }
        }
    }
    pub(crate) fn squeeze_into(&mut self, out: &mut [u8]) {
        if !self.squeezing {
            self.xor(self.at, self.suffix);
            self.xor(self.rate - 1, 0x80);
            permute(&mut self.state, self.rounds);
            self.at = 0;
            self.squeezing = true;
        }
        for byte in out {
            if self.at == self.rate {
                permute(&mut self.state, self.rounds);
                self.at = 0;
            }
            *byte = (self.state[self.at / 8] >> (8 * (self.at % 8))) as u8;
            self.at += 1;
        }
    }
    pub(crate) fn squeeze(mut self, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        self.squeeze_into(&mut out);
        out
    }
}

fn integer(n: u64) -> ([u8; 8], usize) {
    let bytes = n.to_be_bytes();
    (bytes, (n.leading_zeros() as usize / 8).min(7))
}
fn left_encode(n: u64) -> Vec<u8> {
    let (bytes, skip) = integer(n);
    let mut out = vec![8 - skip as u8];
    out.extend_from_slice(&bytes[skip..]);
    out
}
fn right_encode(n: u64) -> Vec<u8> {
    let (bytes, skip) = integer(n);
    let mut out = bytes[skip..].to_vec();
    out.push(8 - skip as u8);
    out
}

pub(crate) fn sha3<const N: usize>(parts: &[&[u8]]) -> [u8; N] {
    let mut s = Sponge::sha3(N);
    for p in parts {
        s.absorb(p);
    }
    let mut out = [0; N];
    s.squeeze_into(&mut out);
    out
}
pub(crate) fn shake(strength: usize, parts: &[&[u8]], len: usize) -> Vec<u8> {
    let mut s = Sponge::shake(strength);
    for p in parts {
        s.absorb(p);
    }
    s.squeeze(len)
}
pub(crate) fn kmac(strength: usize, key: &[u8], customization: &[u8], data: &[u8], len: usize) -> Vec<u8> {
    let mut s = Sponge::cshake(strength, b"KMAC", customization);
    s.byte_pad(&[key]);
    s.absorb(data);
    s.absorb(&right_encode(len as u64 * 8));
    s.squeeze(len)
}

/// KT128 or KT256: TurboSHAKE, or a tree of them over 8 KiB chunks for long inputs.
pub(crate) fn kangaroo(strength: usize, message: &[u8], customization: &[u8], len: usize) -> Vec<u8> {
    const CHUNK: usize = 8192;
    // length_encode: the big-endian bytes of the length, then how many there are.
    let (bytes, _) = integer(customization.len() as u64);
    let skip = (customization.len() as u64).leading_zeros() as usize / 8;
    let mut tail = customization.to_vec();
    tail.extend_from_slice(&bytes[skip.min(8)..]);
    tail.push(8 - skip.min(8) as u8);
    let total = message.len() + tail.len();
    // The input is message || tail without copying the message.
    let feed = |s: &mut Sponge, from: usize, to: usize| {
        if from < message.len() {
            s.absorb(&message[from..to.min(message.len())]);
        }
        if to > message.len() {
            s.absorb(&tail[from.saturating_sub(message.len())..to - message.len()]);
        }
    };
    if total <= CHUNK {
        let mut s = Sponge::turbo(strength, 0x07);
        feed(&mut s, 0, total);
        return s.squeeze(len);
    }
    let mut root = Sponge::turbo(strength, 0x06);
    feed(&mut root, 0, CHUNK);
    root.absorb(&[3, 0, 0, 0, 0, 0, 0, 0]);
    let mut chunks = 0u64;
    let mut from = CHUNK;
    while from < total {
        let to = (from + CHUNK).min(total);
        let mut leaf = Sponge::turbo(strength, 0x0b);
        feed(&mut leaf, from, to);
        root.absorb(&leaf.squeeze(strength / 4));
        chunks += 1;
        from = to;
    }
    let (bytes, _) = integer(chunks);
    let skip = chunks.leading_zeros() as usize / 8;
    root.absorb(&bytes[skip..]);
    root.absorb(&[8 - skip as u8, 0xff, 0xff]);
    root.squeeze(len)
}

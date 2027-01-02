//! The default hasher: a folded-multiply hash (the scheme of foldhash / ahash's fallback).
//! Fast on integer keys (one 64x64->128 multiply per word) and good enough in its low bits
//! (bucket index) and high bits (control byte) for open addressing.
//!
//! RandomState's keys are real std's (random.rs: per-thread OS randomness, k0 + 1 per new), so
//! HashMap iteration order differs between processes and maps, as in real std. The difference
//! from real std: a RandomState's hash function is not SipHash-1-3 (the keys are not a
//! cryptographic secret here; no program can rely on the values of a randomly keyed hash).
//! DefaultHasher::new / default (fixed keys (0, 0)) hash as real std's, SipHash-1-3 over real
//! core's byte stream (sip.rs): their values are the same every run natively, so a program sees the
//! same ones here (a hash written to disk, compared with a native build's).

#![relax(hot)]

use super::sip::SipHasher13;
use super::{BuildHasher, Hasher};

const MULT: u64 = 0x5851_f42d_4c95_7f2d;
const K_BYTES: u64 = 0x243f_6a88_85a3_08d3;
const K_TAIL: u64 = 0x1319_8a2e_0370_7344;
const K_FINISH: u64 = 0xa409_3822_299f_31d0;
const DEFAULT_SEED: u64 = 0x082e_fa98_ec4e_6c89;

#[inline]
fn folded_multiply(x: u64, y: u64) -> u64 {
    let full = (x as u128) * (y as u128);
    (full as u64) ^ ((full >> 64) as u64)
}

#[inline]
fn read_u64(b: &[u8], i: usize) -> u64 {
    (b[i] as u64)
        | ((b[i + 1] as u64) << 8)
        | ((b[i + 2] as u64) << 16)
        | ((b[i + 3] as u64) << 24)
        | ((b[i + 4] as u64) << 32)
        | ((b[i + 5] as u64) << 40)
        | ((b[i + 6] as u64) << 48)
        | ((b[i + 7] as u64) << 56)
}

#[inline]
fn read_u32(b: &[u8], i: usize) -> u64 {
    (b[i] as u64) | ((b[i + 1] as u64) << 8) | ((b[i + 2] as u64) << 16) | ((b[i + 3] as u64) << 24)
}

/// The hasher behind RandomState / DefaultHasher.
#[derive(Clone, Debug)]
pub struct FastHasher {
    acc: u64,
    seed: u64,
}

impl FastHasher {
    #[inline]
    pub const fn with_seed(seed: u64) -> FastHasher {
        FastHasher { acc: seed, seed }
    }
    /// A RandomState's hasher: k0 starts the accumulator, k1 keys every mixing step.
    #[inline]
    pub const fn with_keys(k0: u64, k1: u64) -> FastHasher {
        FastHasher { acc: k0, seed: k1 }
    }
}

impl Default for FastHasher {
    #[inline]
    fn default() -> FastHasher {
        FastHasher::with_seed(DEFAULT_SEED)
    }
}

/// Mixes a byte string of any length into `acc`.
fn mix_bytes(acc: u64, seed: u64, bytes: &[u8]) -> u64 {
    let len = bytes.len();
    let mut acc = acc ^ (len as u64).wrapping_mul(MULT);
    let mut i = 0;
    while i + 16 <= len {
        let a = read_u64(bytes, i);
        let b = read_u64(bytes, i + 8);
        acc = folded_multiply(a ^ acc, b ^ seed ^ K_BYTES);
        i += 16;
    }
    let rem = len - i;
    if rem > 0 {
        let (a, b) = if rem >= 8 {
            (read_u64(bytes, i), read_u64(bytes, len - 8))
        } else if rem >= 4 {
            (read_u32(bytes, i), read_u32(bytes, len - 4))
        } else {
            let lo = bytes[i] as u64;
            let mid = bytes[i + rem / 2] as u64;
            let hi = bytes[len - 1] as u64;
            (lo | (mid << 8) | (hi << 16), 0)
        };
        acc = folded_multiply(a ^ acc, b ^ seed ^ K_TAIL);
    }
    acc
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        folded_multiply(self.acc, self.seed ^ K_FINISH)
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.acc = mix_bytes(self.acc, self.seed, bytes);
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.write_u64(i as u64)
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.write_u64(i as u64)
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(i as u64)
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.acc = folded_multiply(self.acc ^ i, MULT ^ self.seed);
    }
    #[inline]
    fn write_u128(&mut self, i: u128) {
        self.write_u64(i as u64);
        self.write_u64((i >> 64) as u64);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64)
    }
    #[inline]
    fn write_str(&mut self, s: &str) {
        // the length is mixed in by mix_bytes; no 0xff terminator needed
        self.acc = mix_bytes(self.acc, self.seed, s.as_bytes());
    }
}

/// `std::hash::RandomState`: builds FastHashers keyed with real std's random keys (random.rs).
#[derive(Clone)]
pub struct RandomState {
    k0: u64,
    k1: u64,
}

impl RandomState {
    pub fn new() -> RandomState {
        let (k0, k1) = super::random::next_keys();
        RandomState { k0, k1 }
    }
}

// real std: `RandomState { .. }`, the keys not shown
use crate::fmt;
impl fmt::Debug for RandomState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RandomState").finish_non_exhaustive()
    }
}

impl Default for RandomState {
    fn default() -> RandomState {
        RandomState::new()
    }
}

impl BuildHasher for RandomState {
    type Hasher = DefaultHasher;
    #[inline]
    fn build_hasher(&self) -> DefaultHasher {
        DefaultHasher { inner: Inner::Fast(FastHasher::with_keys(self.k0, self.k1)) }
    }
}

/// `std::hash::DefaultHasher` (also at std::collections::hash_map::DefaultHasher): one type, as
/// real std's (`RandomState::Hasher`), its hash chosen where it is made.
#[derive(Clone, Debug)]
pub struct DefaultHasher {
    inner: Inner,
}

#[derive(Clone, Debug)]
enum Inner {
    /// a RandomState's
    Fast(FastHasher),
    /// DefaultHasher::new's: real std's values
    Sip(SipHasher13),
}

impl DefaultHasher {
    #[inline]
    pub const fn new() -> DefaultHasher {
        DefaultHasher { inner: Inner::Sip(SipHasher13::new_with_keys(0, 0)) }
    }
}

impl Default for DefaultHasher {
    #[inline]
    fn default() -> DefaultHasher {
        DefaultHasher::new()
    }
}

impl Hasher for DefaultHasher {
    #[inline]
    fn finish(&self) -> u64 {
        match &self.inner {
            Inner::Fast(h) => h.finish(),
            Inner::Sip(h) => h.finish(),
        }
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        match &mut self.inner {
            Inner::Fast(h) => h.write(bytes),
            Inner::Sip(h) => h.write(bytes),
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        match &mut self.inner {
            Inner::Fast(h) => h.write_u64(i as u64),
            Inner::Sip(h) => h.write_u8(i),
        }
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        match &mut self.inner {
            Inner::Fast(h) => h.write_u64(i as u64),
            Inner::Sip(h) => h.write_u16(i),
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        match &mut self.inner {
            Inner::Fast(h) => h.write_u64(i as u64),
            Inner::Sip(h) => h.write_u32(i),
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        match &mut self.inner {
            Inner::Fast(h) => h.write_u64(i),
            Inner::Sip(h) => h.write_u64(i),
        }
    }
    #[inline]
    fn write_u128(&mut self, i: u128) {
        match &mut self.inner {
            Inner::Fast(h) => h.write_u128(i),
            Inner::Sip(h) => h.write_u128(i),
        }
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        match &mut self.inner {
            Inner::Fast(h) => h.write_u64(i as u64),
            Inner::Sip(h) => h.write_usize(i),
        }
    }
    #[inline]
    fn write_str(&mut self, s: &str) {
        match &mut self.inner {
            Inner::Fast(h) => h.write_str(s),
            Inner::Sip(h) => h.write_str(s),
        }
    }
}

//! Hash maps for keys the program makes itself: ids, handles, enum tuples.
//!
//! The hash is not seeded, so a page can craft collisions. Keys that hold page text or
//! script values with page-chosen bits stay on std's hasher.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Clone, Copy, Debug, Default)]
pub struct FastHasher(u64);

const K: u64 = 0x9e37_79b9_7f4a_7c15;

impl FastHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(K);
    }
}

impl Hasher for FastHasher {
    /// The table picks buckets by the low bits and tags by the top seven. A product's bits
    /// depend only on the key bits below them, so fold the high half down on both sides of
    /// one more product.
    #[inline]
    fn finish(&self) -> u64 {
        let n = (self.0 ^ (self.0 >> 32)).wrapping_mul(K);
        n ^ (n >> 32)
    }

    #[inline]
    fn write_u8(&mut self, n: u8) { self.add(n.into()); }
    #[inline]
    fn write_u16(&mut self, n: u16) { self.add(n.into()); }
    #[inline]
    fn write_u32(&mut self, n: u32) { self.add(n.into()); }
    #[inline]
    fn write_u64(&mut self, n: u64) { self.add(n); }
    #[inline]
    fn write_usize(&mut self, n: usize) { self.add(n as u64); }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
    }
}

pub type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;
pub type FastSet<K> = HashSet<K, BuildHasherDefault<FastHasher>>;

#[test]
fn sequential_and_high_bit_keys_spread_over_buckets_and_tags() {
    use std::hash::BuildHasher;
    let build = BuildHasherDefault::<FastHasher>::default();
    for shift in [0, 24, 40] {
        let hashes: Vec<u64> = (1..=1024u64).map(|n| build.hash_one(n << shift)).collect();
        let buckets: HashSet<u64> = hashes.iter().map(|h| h & 1023).collect();
        let tags: HashSet<u64> = hashes.iter().map(|h| h >> 57).collect();
        assert!(buckets.len() > 512, "shift {shift}: {} buckets", buckets.len());
        assert!(tags.len() > 64, "shift {shift}: {} tags", tags.len());
    }
}

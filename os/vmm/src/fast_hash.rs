//! Maps keyed by integers that a guest chooses. Two multiplications per key instead of SipHash.
//! The secret is random, so a guest cannot choose keys that share a bucket.
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

pub(crate) type FastMap<K, V> = HashMap<K, V, FastState>;
pub(crate) type FastSet<K> = HashSet<K, FastState>;

#[derive(Clone, Copy)]
pub(crate) struct FastState([u64; 2]);

impl Default for FastState {
    fn default() -> Self {
        static SECRET: OnceLock<[u64; 2]> = OnceLock::new();
        Self(*SECRET.get_or_init(|| {
            let random = RandomState::new();
            // Odd multiplier != u64::MAX (u64::MAX collapses fold(a, u64::MAX) for all a != 0).
            [random.hash_one(0), (random.hash_one(1) & !2) | 1]
        }))
    }
}

impl BuildHasher for FastState {
    type Hasher = FastHasher;
    fn build_hasher(&self) -> FastHasher { FastHasher { hash: self.0[0], factor: self.0[1] } }
}

pub(crate) struct FastHasher {
    hash: u64,
    factor: u64,
}

/// Both halves of the product, so that every bit reaches the low bits, which pick a bucket, and
/// the high ones, which are its tag.
fn fold(a: u64, b: u64) -> u64 {
    let product = u128::from(a) * u128::from(b);
    product as u64 ^ (product >> 64) as u64
}

impl Hasher for FastHasher {
    // One product by an unlucky secret leaves evenly spaced keys in few buckets.
    fn finish(&self) -> u64 { fold(self.hash, 0x9e37_79b9_7f4a_7c15) }

    fn write_u64(&mut self, n: u64) { self.hash = fold(self.hash ^ n, self.factor); }

    fn write_u32(&mut self, n: u32) { self.write_u64(n.into()); }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_keys_spread_over_buckets_and_tags() {
        // The second secret is one of those that need the last step of `finish`.
        for (state, shift) in [FastState::default(), FastState([0, 1])].into_iter().flat_map(|s| [0, 4, 12, 32, 48].map(|n| (s, n))) {
            let hashes: Vec<u64> = (0..4096u64).map(|n| state.hash_one(n << shift)).collect();
            // A random function fills about 2590 of 4096 buckets and all 128 tags.
            let buckets: HashSet<_> = hashes.iter().map(|h| h % 4096).collect();
            let tags: HashSet<_> = hashes.iter().map(|h| h >> 57).collect();
            assert!(buckets.len() > 2300 && tags.len() > 120, "{shift}: {} buckets, {} tags", buckets.len(), tags.len());
        }
    }
}
